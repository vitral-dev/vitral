//! `size [--timed-build]`: the size-related numbers FINDINGS.md quotes (binary sizes, lock files, how much
//! of each web API the bundles use). Each number comes from a shell command that is run here verbatim
//! with `bash -c`; the same string is stored in the record, so the record is the reproduction.
//! `$CARGO_TARGET_DIR` is the target directory of the running binary (`<dir>/release/<bin>`).

use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

use crate::report;

/// (api, extended regex): matching lines are counted per bundle, a rough proxy for use of that API.
const API_PATTERNS: [(&str, &str); 6] = [
    ("streams", "ReadableStream|WritableStream|TransformStream"),
    ("FormData", "FormData"),
    ("AbortController_Signal", "AbortController|AbortSignal"),
    (
        "crypto",
        "crypto\\.subtle|getRandomValues|randomUUID|SubtleCrypto",
    ),
    ("Blob_TextCoders", "\\bBlob\\b|TextEncoder|TextDecoder"),
    ("Headers_URL", "\\bHeaders\\b|new URL|URLSearchParams"),
];

const BUNDLES: [&str; 4] = ["stripe", "openai", "resend", "cloudflare"];
const BINS: [&str; 2] = ["bare", "vitral-spike-web-apis"];

struct Sh {
    target: PathBuf,
}

impl Sh {
    /// Runs `command` in the spike directory and returns its trimmed stdout.
    fn run(&self, command: &str) -> String {
        let out = Command::new("bash")
            .arg("-c")
            .arg(command)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("CARGO_TARGET_DIR", &self.target)
            .output()
            .expect("spawn bash");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

fn number(s: &str) -> Value {
    s.parse::<u64>().map_or_else(|_| json!(s), |n| json!(n))
}

pub fn run(args: &[String]) {
    let exe = std::env::current_exe().expect("exe");
    let target = exe
        .parent()
        .and_then(std::path::Path::parent)
        .expect("target dir")
        .to_path_buf();
    let sh = Sh { target };
    let mut rows: Vec<Vec<String>> = vec![];
    let mut put = |what: &str, command: &str, value: Value, extra: Value| {
        rows.push(vec![what.into(), value.to_string()]);
        let mut rec = json!({"what": what, "value": value, "command": command});
        if let (Some(r), Some(e)) = (rec.as_object_mut(), extra.as_object()) {
            r.extend(e.clone());
        }
        report::record("size", rec);
    };

    for bin in BINS {
        let cmd = format!("stat -c %s \"$CARGO_TARGET_DIR/release/{bin}\"");
        put(
            &format!("binary_bytes_unstripped:{bin}"),
            &cmd,
            number(&sh.run(&cmd)),
            json!({}),
        );
        let cmd = format!(
            "t=$(mktemp -d \"$CARGO_TARGET_DIR/size.XXXXXX\") && strip -o \"$t/x\" \"$CARGO_TARGET_DIR/release/{bin}\" && stat -c %s \"$t/x\"; rm -r \"$t\""
        );
        put(
            &format!("binary_bytes_stripped:{bin}"),
            &cmd,
            number(&sh.run(&cmd)),
            json!({}),
        );
    }

    let cmd = "grep -c '^\\[\\[package\\]\\]' Cargo.lock";
    put(
        "lock_packages_spike",
        cmd,
        number(&sh.run(cmd)),
        json!({"note": "includes the spike package itself"}),
    );
    let cmd = "grep -c '^\\[\\[package\\]\\]' ../../Cargo.lock";
    put("lock_packages_engine", cmd, number(&sh.run(cmd)), json!({}));
    let cmd = "names() { sed -n 's/^name = \"\\(.*\\)\"$/\\1/p' \"$1\" | sort -u; }; comm -23 <(names Cargo.lock) <(names ../../Cargo.lock) | wc -l";
    put(
        "lock_crate_names_not_in_engine_lock",
        cmd,
        number(&sh.run(cmd)),
        json!({"note": "crate names only; a different version of a shared crate is not counted"}),
    );
    for krate in ["rustls", "aws-lc-sys", "native-tls"] {
        for (which, file) in [("spike", "Cargo.lock"), ("engine", "../../Cargo.lock")] {
            let cmd = format!("grep -c '^name = \"{krate}\"$' {file}");
            put(
                &format!("lock_entries:{krate}:{which}"),
                &cmd,
                number(&sh.run(&cmd)),
                json!({}),
            );
        }
    }

    for (api, pattern) in API_PATTERNS {
        let (mut total, mut with_match) = (0u64, 0u64);
        let mut per = serde_json::Map::new();
        for b in BUNDLES {
            let n: u64 = sh
                .run(&format!("grep -cE '{pattern}' bundles/out/{b}.js"))
                .parse()
                .unwrap_or(0);
            total += n;
            with_match += u64::from(n > 0);
            per.insert(b.into(), json!(n));
        }
        put(
            &format!("bundle_lines:{api}"),
            &format!("grep -cE '{pattern}' bundles/out/<bundle>.js"),
            json!(total),
            json!({"bundles_with_a_match": with_match, "per_bundle": per}),
        );
    }

    if args.iter().any(|a| a == "--timed-build") {
        let cmd = "s=$(mktemp -d) && start=$(date +%s) && CARGO_TARGET_DIR=\"$s\" cargo build --release --quiet && end=$(date +%s); rm -r \"$s\"; echo $((end - start))";
        let secs = sh.run(cmd);
        let cores = std::thread::available_parallelism().map_or(0, usize::from);
        put(
            "clean_release_build_seconds",
            cmd,
            number(&secs),
            json!({"cores": cores, "note": "one run, dependencies already in the cargo registry cache; includes fetching the prebuilt V8 archive; empty or non-numeric means the build failed"}),
        );
    }

    report::table(&["what", "value"], &rows);
}
