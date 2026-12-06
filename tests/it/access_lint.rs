//! The access lint (`src/access_lint.rs`) over the scenes shipped in the repo: every public `query`,
//! `mutation`, and `httpAction` declares `access`, there is no public `action`, and a `custom` with
//! `tenantId` calls `requireMember` (or an access helper) or carries `// vitral:public — reason`.
//! Also, scenes deployed together do not repeat file-level names (they share a single
//! namespace). Does not need Postgres; `tests/it/access_repo.rs` checks the same thing
//! against the real load.
use std::path::PathBuf;

use vitral::access_lint;

use crate::support;
use support::{assert_no_repeats, booking_set, crm_set, orgs_set, scene_files};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn repo_scenes_pass_the_access_lint() {
    let dirs = [
        "scenes",
        "scenes/orgs",
        "templates/scenes-repo/scenes",
        "templates/crm/scenes",
        "templates/booking/scenes",
        "templates/dev/scenes",
    ];
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for dir in dirs {
        let report = access_lint::check_dir(&root().join(dir)).unwrap();
        let has_scene = std::fs::read_dir(root().join(dir))
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".ts"));
        assert!(has_scene, "{dir} has no .ts files: did it move?");
        found.extend(report.findings.into_iter().map(|f| f.to_string()));
        skipped.extend(report.skipped);
    }
    assert!(skipped.is_empty(), "files the lint could not check: {skipped:?}");
    assert!(found.is_empty(), "public functions without a declaration or an access check:\n{}", found.join("\n"));
}

#[test]
fn lint_looks_at_real_scenes() {
    // If the directory changed shape and no scene were left, the test above
    // would pass without checking anything.
    let dir = root().join("scenes");
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".ts") && !n.ends_with(".d.ts"))
        .collect();
    assert!(names.len() >= 6, "{names:?}");
    let sample = std::fs::read_to_string(dir.join("board.ts")).unwrap();
    // Without `access` the function is flagged, even if the handler still calls `requireMember`.
    let without = sample.replace("access: \"member\",", "");
    let found = access_lint::check_source("board.ts", &without);
    assert!(found.iter().any(|f| f.name == "listTasks" && f.message.starts_with("missing access")), "{found:?}");
    assert!(found.iter().any(|f| f.name == "addTask" && f.message.starts_with("missing access")), "{found:?}");
    assert!(access_lint::check_source("board.ts", &sample).is_empty());
    // So is a public action: it is gated like a mutation.
    let effects = std::fs::read_to_string(dir.join("effects.ts")).unwrap();
    let found = access_lint::check_source("effects.ts", &effects.replace("internalAction(\"deliverPing\"", "action(\"deliverPing\""));
    assert!(found.iter().any(|f| f.name == "deliverPing" && f.kind == "action"), "{found:?}");
}

#[test]
fn file_level_names_are_not_repeated() {
    let scenes = scene_files("scenes");
    // The sets a deployment loads together.
    let sets: Vec<(&str, Vec<PathBuf>)> = vec![
        ("scenes/", scenes.clone()),
        ("templates/scenes-repo", scene_files("templates/scenes-repo/scenes")),
        ("templates/crm + members.ts", crm_set()),
        ("templates/booking + members.ts", booking_set()),
        ("templates/dev", scene_files("templates/dev/scenes")),
        ("scenes/orgs", orgs_set()),
    ];
    assert_no_repeats(&sets);
}

#[test]
fn members_ts_prefixes_everything_it_declares() {
    let source = std::fs::read_to_string(root().join("scenes/members.ts")).unwrap();
    let names = access_lint::top_level_names(&source);
    assert!(names.len() >= 10, "{names:?}");
    let loose: Vec<_> = names.iter().filter(|(n, _)| !n.starts_with("members") && !n.starts_with("MEMBERS_")).collect();
    assert!(loose.is_empty(), "names without a members*/MEMBERS_* prefix in scenes/members.ts: {loose:?}");
}

#[test]
fn orgs_ts_prefixes_everything_it_declares() {
    let source = std::fs::read_to_string(root().join("scenes/orgs/orgs.ts")).unwrap();
    let names = access_lint::top_level_names(&source);
    assert!(names.len() >= 20, "{names:?}");
    let loose: Vec<_> = names.iter().filter(|(n, _)| !n.starts_with("orgs") && !n.starts_with("ORGS_")).collect();
    assert!(loose.is_empty(), "names without an orgs*/ORGS_* prefix in scenes/orgs/orgs.ts: {loose:?}");
    // It shares the namespace with the repo scenes, except `members.ts` (which it replaces).
    let members = std::fs::read_to_string(root().join("scenes/members.ts")).unwrap();
    for (name, _) in access_lint::top_level_names(&members) {
        assert!(!names.iter().any(|(n, _)| *n == name), "{name} is in both members.ts and orgs.ts");
    }
}
