// xazz-runner/src/main.rs
//
// xazz IPC bridge — a lightweight relay between the CLI and the execution engine
//
// ✅  This binary does not link Polars/tokio/rayon/reqwest/hyper.
// ✅  Allowed dependencies: serde, serde_json, std only
//
// Architecture:
//   xazz CLI (NO Polars)
//     ↓ std::process::Command (spawn)
//   xazz-runner  (NO Polars — this binary)
//     ↓ std::process::Command (spawn)
//   xazz-exec    (Polars + tokio + rayon isolated)
//
// Communication protocol:
//   - xazz CLI → xazz-runner : passes CLI args through
//   - xazz-runner → xazz-exec : passes args through as-is, inherits stdout/stderr
//   - exit code: propagates the xazz-exec exit code as-is

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default maximum execution time (seconds) for the execution engine (xazz-exec).
/// Overridable via the `XAZZ_EXEC_TIMEOUT_SECS` environment variable (values ≤ 0 ignored).
const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 300;

/// Higher default applied when the CLI signals that the program runs `train(...)`
/// (`--train-hint`, issue #103). Deep-learning/sweep pipelines regularly exceed the
/// 300s default; the CLI detects `train` statically and passes this hint so the
/// engine is not silently truncated. `XAZZ_EXEC_TIMEOUT_SECS` still overrides it.
const TRAIN_EXEC_TIMEOUT_SECS: u64 = 3600;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();

    // ── CLI→runner hint: the program contains `train(...)` (issue #103) ────────
    // Consumed here and NOT forwarded to the engine; it only raises the default
    // execution timeout so long DL/sweep pipelines are not silently truncated.
    let train_hint = args.iter().any(|a| a == "--train-hint");
    args.retain(|a| a != "--train-hint");

    // ── helper flags: --version / --help / --check-engine ───────────────────
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("xazz-runner {}", VERSION);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return;
    }

    // Diagnose execution-engine presence/availability (check only, no changes)
    if args
        .iter()
        .any(|a| a == "--check-engine" || a == "--doctor")
    {
        check_engine();
        return;
    }

    if args.is_empty() {
        eprintln!(
            "[xazz-runner] usage: xazz-runner <file.xzz|file.csv> [--verbose] [--output <path.csv>]"
        );
        eprintln!("[xazz-runner] helpers: --version | --help | --check-engine");
        std::process::exit(1);
    }

    // ── resolve the xazz-exec binary path ─────────────────────────────────────
    let exec_path = match resolve_exec_binary() {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[xazz-runner] ERROR: {}", msg);
            std::process::exit(1);
        }
    };

    // ── spawn the xazz-exec subprocess ───────────────────────────────────────
    // stdin/stdout/stderr inherited → transparent IPC relay
    // The execution time limit (timeout) is lightweight hardening against DoS.
    // (Note: this is process isolation, not an OS sandbox — seccomp/landlock
    //  are a separate milestone)
    let mut child = Command::new(&exec_path)
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap_or_else(|e| {
            eprintln!(
                "[xazz-runner] ERROR: could not start the xazz-exec execution engine."
            );
            eprintln!("[xazz-runner] path  : {}", exec_path.display());
            eprintln!("[xazz-runner] cause : {}", e);
            eprintln!(
                "[xazz-runner] check that the xazz-exec binary is in the same directory as xazz-runner."
            );
            std::process::exit(1);
        });

    let explicit_timeout = std::env::var("XAZZ_EXEC_TIMEOUT_SECS").ok();
    let timeout_secs = resolve_timeout_secs(explicit_timeout.as_deref(), train_hint);

    let started = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if started.elapsed().as_secs() >= timeout_secs {
                    let _ = child.kill();
                    let _ = child.wait();
                    eprintln!("{}", timeout_error_message(timeout_secs));
                    std::process::exit(1);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                eprintln!("[xazz-runner] ERROR: failed to check execution engine status: {e}");
                std::process::exit(1);
            }
        }
    };

    // propagate the xazz-exec exit code as-is
    std::process::exit(code);
}

/// Builds the user-facing message shown when the execution engine exceeds its time limit.
///
/// The default limit (`DEFAULT_EXEC_TIMEOUT_SECS`) is unchanged; this only makes the
/// escalation path explicit so long `train`/sweep runs are not silently truncated.
fn timeout_error_message(timeout_secs: u64) -> String {
    format!(
        "[xazz-runner] ERROR: execution exceeded {timeout_secs}s — engine terminated. \
         Long-running `train`/sweep pipelines often need more time: set \
         XAZZ_EXEC_TIMEOUT_SECS to the number of seconds to allow \
         (defaults: {DEFAULT_EXEC_TIMEOUT_SECS}s, or {TRAIN_EXEC_TIMEOUT_SECS}s when the \
         program runs `train`; values ≤ 0 are ignored)."
    )
}

/// Resolves the effective execution timeout (seconds).
///
/// An explicit `XAZZ_EXEC_TIMEOUT_SECS` value wins (values ≤ 0 or unparsable are
/// ignored, matching the previous behaviour). Otherwise the CLI's `--train-hint`
/// selects the higher default so long DL/sweep runs are not silently truncated.
fn resolve_timeout_secs(explicit: Option<&str>, train_hint: bool) -> u64 {
    explicit
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(if train_hint {
            TRAIN_EXEC_TIMEOUT_SECS
        } else {
            DEFAULT_EXEC_TIMEOUT_SECS
        })
}

fn print_usage() {
    println!("xazz-runner {} — Xazz execution-engine IPC bridge", VERSION);
    println!();
    println!("usage:");
    println!("  xazz-runner <file.xzz|file.csv> [--verbose] [--output <path.csv>]");
    println!();
    println!("  --version, -V        print version");
    println!("  --help, -h           show this help");
    println!("  --check-engine       diagnose availability of the execution engine (xazz-exec)");
    println!();
    println!("  --train-hint         internal: the program runs `train(...)`, so use the higher");
    println!(
        "                       default execution timeout ({TRAIN_EXEC_TIMEOUT_SECS}s). Set by the xazz CLI."
    );
    println!();
    println!("environment:");
    println!(
        "  XAZZ_EXEC_TIMEOUT_SECS  execution time limit in seconds \
         (default {DEFAULT_EXEC_TIMEOUT_SECS}, or {TRAIN_EXEC_TIMEOUT_SECS} with --train-hint; values ≤ 0 ignored)"
    );
}

/// Diagnoses the existence and runnability of the xazz-exec execution engine.
///
/// Exit code: 0 = ok, 1 = engine missing/not runnable
fn check_engine() {
    let mut ok = true;
    println!("[xazz-runner] execution-engine diagnostics");

    let exec_path = match resolve_exec_binary() {
        Ok(p) => {
            println!("  engine path : {}", p.display());
            p
        }
        Err(msg) => {
            eprintln!("  error      : {}", msg);
            eprintln!(
                "[xazz-runner] diagnostics failed — place xazz-exec in the same directory as xazz-runner, or set XAZZ_EXEC_PATH."
            );
            std::process::exit(1);
        }
    };

    if exec_path.exists() {
        println!("  exists     : yes");
    } else {
        println!("  exists     : no");
        ok = false;
    }

    // runnability is verified by actually invoking --version
    if ok {
        match Command::new(&exec_path).arg("--version").output() {
            Ok(out) => {
                let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                println!(
                    "  runnable   : yes ({}{})",
                    ver,
                    if out.status.success() {
                        ""
                    } else {
                        " [abnormal exit]"
                    }
                );
                if !out.status.success() {
                    ok = false;
                }
            }
            Err(e) => {
                println!("  runnable   : no ({})", e);
                ok = false;
            }
        }
    }

    if ok {
        println!("[xazz-runner] diagnostics passed — execution engine available");
    } else {
        eprintln!(
            "[xazz-runner] diagnostics failed — place xazz-exec in the same directory as xazz-runner, or set XAZZ_EXEC_PATH."
        );
    }
    std::process::exit(if ok { 0 } else { 1 });
}

/// Resolves the xazz-exec binary path.
///
/// Priority:
/// 1. `XAZZ_EXEC_PATH` environment variable (deployment hardening)
/// 2. Same directory as the current executable (xazz-runner)
///
/// No PATH fallback is performed (prevents arbitrary code execution via PATH shadowing).
/// Returns `Err` if not found (fail-closed).
fn resolve_exec_binary() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let exec_name = "xazz-exec.exe";
    #[cfg(not(target_os = "windows"))]
    let exec_name = "xazz-exec";

    // 1. Pin the path via env var (deployment hardening)
    if let Ok(pinned) = std::env::var("XAZZ_EXEC_PATH")
        && !pinned.trim().is_empty()
    {
        return Ok(PathBuf::from(pinned));
    }

    // 2. Look next to the current executable
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        let candidate = dir.join(exec_name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    Err("xazz-exec 실행 엔진을 찾을 수 없습니다 (PATH 폴백은 보안상 비활성화됨). \
         XAZZ_EXEC_PATH 로 절대 경로를 지정하거나 xazz-exec 를 xazz-runner 와 같은 디렉터리에 배치하세요.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_message_reports_limit_and_escalation() {
        let msg = timeout_error_message(45);
        assert!(msg.contains("45s"), "limit missing: {msg}");
        assert!(
            msg.contains("XAZZ_EXEC_TIMEOUT_SECS"),
            "env var missing: {msg}"
        );
        assert!(
            msg.contains(&DEFAULT_EXEC_TIMEOUT_SECS.to_string()),
            "default missing: {msg}"
        );
        assert!(msg.contains("train"), "long-run hint missing: {msg}");
    }

    #[test]
    fn resolve_timeout_uses_train_default_only_without_explicit_override() {
        // No override: the hint selects the higher default.
        assert_eq!(resolve_timeout_secs(None, true), TRAIN_EXEC_TIMEOUT_SECS);
        assert_eq!(resolve_timeout_secs(None, false), DEFAULT_EXEC_TIMEOUT_SECS);
    }

    #[test]
    fn resolve_timeout_prefers_explicit_value_over_train_hint() {
        assert_eq!(resolve_timeout_secs(Some("120"), true), 120);
        assert_eq!(resolve_timeout_secs(Some("120"), false), 120);
    }

    #[test]
    fn resolve_timeout_ignores_non_positive_or_unparsable_override() {
        assert_eq!(
            resolve_timeout_secs(Some("0"), true),
            TRAIN_EXEC_TIMEOUT_SECS
        );
        assert_eq!(
            resolve_timeout_secs(Some("abc"), false),
            DEFAULT_EXEC_TIMEOUT_SECS
        );
        assert_eq!(
            resolve_timeout_secs(Some("-5"), true),
            TRAIN_EXEC_TIMEOUT_SECS
        );
    }
}
