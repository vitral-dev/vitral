//! Helpers shared by the access tests that run over the repo's scenes.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use vitral::access_lint;

static SEQ: AtomicUsize = AtomicUsize::new(0);

pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The top-level `*.ts` files in a repo folder (excluding `*.d.ts`).
pub fn scene_files(dir: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(root().join(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.ends_with(".ts") && !name.ends_with(".d.ts")
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "{dir} has no scenes: was it moved?");
    files
}

pub fn only(dir: &str, names: &[&str]) -> Vec<PathBuf> {
    scene_files(dir).into_iter().filter(|p| names.contains(&p.file_name().unwrap().to_str().unwrap())).collect()
}

/// What the CRM template deploys with: `members.ts` of the scenes-repo template (what `access: "member"`
/// reads) and the CRM scenes.
pub fn crm_set() -> Vec<PathBuf> {
    let mut files = only("templates/scenes-repo/scenes", &["members.ts"]);
    files.extend(scene_files("templates/crm/scenes"));
    files
}

/// What the booking template deploys with: `members.ts` of the scenes-repo template and the booking scenes.
pub fn booking_set() -> Vec<PathBuf> {
    let mut files = only("templates/scenes-repo/scenes", &["members.ts"]);
    files.extend(scene_files("templates/booking/scenes"));
    files
}

/// What an orgs deployment loads: `scenes/orgs/orgs.ts` instead of `scenes/members.ts`,
/// alongside the rest of the repo's scenes.
pub fn orgs_set() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = scene_files("scenes")
        .into_iter()
        .filter(|p| p.file_name().unwrap() != "members.ts")
        .collect();
    files.extend(scene_files("scenes/orgs"));
    files
}

/// Temporary folder holding the given files (copied, with `edit` applied to the text); removed on drop.
pub struct Dir(PathBuf);

impl Dir {
    pub fn new(files: &[PathBuf], edit: impl Fn(&str) -> String) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("vitral-access-repo-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        for file in files {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(path.join(file.file_name().unwrap()), edit(&text)).unwrap();
        }
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn keep(text: &str) -> String {
    text.to_string()
}

/// With every `access:` declaration removed (each one sits on its own line) and top-level
/// `internalAction`s turned into `action`.
pub fn stripped(text: &str) -> String {
    let out = text
        .lines()
        .filter(|l| !(l.starts_with("  access:") && l.ends_with(',')))
        .map(|l| match l.strip_prefix("internalAction(") {
            Some(rest) => format!("action({rest}"),
            None => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    // An annotation in any other form (inline, quoted) would survive and weaken the comparison.
    let left = out.lines().find(|l| !l.trim_start().starts_with("//") && l.contains("access:"));
    assert!(left.is_none(), "an `access:` was left in place: {left:?}");
    out
}

/// Names mentioned in the `enforce` error: `- name (kind) does not declare access…`.
pub fn names_in_error(err: &str) -> BTreeSet<String> {
    err.lines()
        .filter_map(|line| line.strip_prefix("  - "))
        .map(|line| {
            let head = &line[..line.find(" does not declare access").unwrap_or_else(|| panic!("unexpected line: {line}"))];
            head.rsplit_once(" (").unwrap().0.to_string()
        })
        .collect()
}

/// Cross-file contracts: they are read or defined in more than one scene.
pub const CROSS_FILE: &[&str] = &["onWaMessage", "waSendSchedule"];

/// No top-level name repeats within a set.
pub fn assert_no_repeats(sets: &[(&str, Vec<PathBuf>)]) {
    let mut problems = Vec::new();
    for (label, files) in sets {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for file in files {
            let source = std::fs::read_to_string(file).unwrap();
            let short = file.strip_prefix(root()).unwrap().display().to_string();
            for (name, line) in access_lint::top_level_names(&source) {
                if CROSS_FILE.contains(&name.as_str()) {
                    continue;
                }
                if let Some(first) = seen.insert(name.clone(), format!("{short}:{line}")) {
                    problems.push(format!("[{label}] «{name}» in {short}:{line} is already in {first}"));
                }
            }
        }
        assert!(!files.is_empty(), "[{label}] no scenes found: were they moved?");
    }
    assert!(problems.is_empty(), "top-level names repeated across scenes that load together:\n{}", problems.join("\n"));
}

