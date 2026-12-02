//! Throwaway measurement harness for the web-APIs spike. Not part of the engine build.

mod apis;
mod bare_rt;
mod churn;
mod cleanup;
mod cold;
mod guard;
mod guard_cmd;
mod mock;
mod report;
mod size;
mod smoke;
mod startup;
mod web;

fn main() {
    guard::sanitize_proxy_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("apis") => apis::run(),
        Some("startup") => startup::run(),
        Some("snapshot-build") => startup::snapshot_build(),
        Some("cold") => cold::run(&args[1..]),
        Some("sdk-smoke") => smoke::run(),
        Some("guard") => guard_cmd::run(),
        Some("cleanup") => cleanup::run(),
        Some("churn") => churn::run(&args[1..]),
        Some("size") => size::run(&args[1..]),
        _ => {
            eprintln!(
                "usage: vitral-spike-web-apis <apis|startup|cold|sdk-smoke|guard|cleanup|churn|size> [args]"
            );
            std::process::exit(2);
        }
    }
}
