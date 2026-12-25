//! Tests for reap.rs -- abandoned dev/test process reporting.
//!
//! Every test runs against a fixture proc tree written to a temp dir, not
//! the live `/proc`. The module is report-only by construction, so the
//! assertions that matter most are the *negative* ones: a process that is
//! busy, young, attached to a terminal, or not on the allowlist must never
//! reach the report. A false positive here points a human at a live
//! session, so the tests lean on the exclusions.

use super::*;
use std::fs;
use std::path::{Path, PathBuf};

const TICKS: u64 = 100;

/// Default cgroup for fixture processes: an abandoned tmux-pane scope.
const TEST_SCOPE: &str =
    "/user.slice/user-1000.slice/user@1000.service/app.slice/tmux-spawn-test.scope";

/// Seconds of uptime a process must have to look abandoned at 24h idle.
const DAY_SECS: u64 = 24 * 3600;

struct Fixture {
    root: PathBuf,
    boot_time: u64,
    now: u64,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let root =
            std::env::temp_dir().join(format!("dracon-reap-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("fixture proc root");
        // A fixed epoch so elapsed arithmetic is exact, not wall-clock.
        let boot_time = 1_700_000_000;
        Fixture {
            root,
            boot_time,
            now: boot_time + 10 * DAY_SECS,
        }
    }

    /// Write one process into the fixture tree.
    ///
    /// `age_secs` is how old the process is *at scan time*, so the
    /// starttime is derived from `now` rather than from boot; otherwise
    /// every test would measure `now - age` and assert the wrong number.
    /// Going through the scanner's own elapsed calculation is the point:
    /// the stat fixture is real enough to exercise it.
    #[allow(clippy::too_many_arguments)]
    fn proc(
        &self,
        pid: i32,
        comm: &str,
        args: &[&str],
        state: char,
        tty_nr: i32,
        cpu_secs: u64,
        age_secs: u64,
        rss_kb: u64,
    ) {
        self.proc_owned(
            pid, 1224, comm, args, state, tty_nr, cpu_secs, age_secs, rss_kb,
        );
    }

    /// `proc` with an explicit parent PID, for the pressure-orphan scan
    /// (whose whole point is the parent). Pair with `fake_parent`.
    #[allow(clippy::too_many_arguments)]
    fn proc_owned(
        &self,
        pid: i32,
        ppid: i32,
        comm: &str,
        args: &[&str],
        state: char,
        tty_nr: i32,
        cpu_secs: u64,
        age_secs: u64,
        rss_kb: u64,
    ) {
        let dir = self.root.join(pid.to_string());
        fs::create_dir_all(&dir).expect("pid dir");
        let uptime_secs = self.now - self.boot_time;
        let starttime = uptime_secs.saturating_sub(age_secs) * TICKS;
        let utime = cpu_secs * TICKS;
        // utime and stime are summed by the parser (lifetime CPU), so all
        // of the fixture's budget goes in utime to keep `cpu_secs` meaning
        // the total rather than each half of it.
        let stime = 0;
        // Fields are the kernel's 1-indexed ones; comm sits at 2 and may
        // contain spaces, exactly as on a real host. After comm the order
        // is state ppid pgrp session tty_nr tpgid flags minflt cminflt
        // majflt cmajflt utime stime cutime cstime priority nice
        // num_threads itrealvalue starttime.
        let stat = format!(
            "{pid} ({comm}) {state} {ppid} {pgrp} {session} {tty_nr} 0 -1 4194304 0 0 0 \
             {utime} {stime} 0 0 20 0 1 0 {starttime} 0 0 0 0 0 0 0 0 0 0 0 0 17 2 0 0 0 0 0",
            pgrp = pid,
            session = pid,
        );
        fs::write(dir.join("stat"), stat).expect("stat");
        fs::write(dir.join("comm"), format!("{comm}\n")).expect("comm");
        // A pane-style scope: not a supervised service. Tests that need a
        // service or a live session overwrite it.
        fs::write(dir.join("cgroup"), format!("0::{}\n", TEST_SCOPE)).expect("cgroup");
        let mut cmdline: Vec<u8> = Vec::new();
        for arg in args {
            cmdline.extend_from_slice(arg.as_bytes());
            cmdline.push(0);
        }
        fs::write(dir.join("cmdline"), cmdline).expect("cmdline");
        fs::write(
            dir.join("status"),
            format!("Name:\t{comm}\nUid:\t1000\t1000\t1000\t1000\nVmRSS:\t{rss_kb} kB\n"),
        )
        .expect("status");
    }

    /// A realistic abandoned dev server: sleeping, no tty, 5s of lifetime
    /// CPU, three days old, 64 MiB.
    fn abandoned_server(&self, pid: i32, comm: &str, args: &[&str]) {
        self.proc(pid, comm, args, 'S', 0, 5, 3 * DAY_SECS, 65_536);
    }

    fn scan(&self, policy: &ReapPolicy) -> Vec<ReapCandidate> {
        scan_reap_candidates(&self.root, policy, self.boot_time, self.now, TICKS)
    }

    fn default_scan(&self) -> Vec<ReapCandidate> {
        self.scan(&ReapPolicy::default())
    }

    /// A bare parent entry: only `comm` matters, because orphanhood is
    /// decided by the parent's command name, not its state.
    fn fake_parent(&self, pid: i32, comm: &str) {
        let dir = self.root.join(pid.to_string());
        fs::create_dir_all(&dir).expect("parent dir");
        fs::write(dir.join("comm"), format!("{comm}\n")).expect("parent comm");
    }

    /// The `/proc/<pid>/exe` symlink: the authoritative executable name.
    fn exe_symlink(&self, pid: i32, target: &str) {
        let dir = self.root.join(pid.to_string());
        fs::create_dir_all(&dir).expect("pid dir");
        let _ = fs::remove_file(dir.join("exe"));
        std::os::unix::fs::symlink(target, dir.join("exe")).expect("exe symlink");
    }

    fn orphan_scan(&self, policy: &ReapPolicy) -> Vec<ReapCandidate> {
        scan_pressure_orphans(&self.root, policy, self.boot_time, self.now, TICKS)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn policy() -> ReapPolicy {
    ReapPolicy::default()
}

/// One abandoned server in a fresh tree, scanned exactly once. Every
/// re-verification test below mutates the tree (or the candidate) between
/// this scan and `verify_candidate_for_reap`: the scan result is stale by
/// construction, and the kill decision must not trust it.
fn scanned_candidate(fx: &Fixture) -> ReapCandidate {
    fx.abandoned_server(
        4242,
        "node",
        &["node", "scripts/e2e-harness.mjs", "serve", "1491"],
    );
    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "fixture must scan as exactly one candidate");
    found.into_iter().next().unwrap()
}

#[test]
fn reverification_accepts_an_unchanged_candidate() {
    let fx = Fixture::new("reverify-ok");
    let cand = scanned_candidate(&fx);
    assert!(verify_candidate_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn reverification_rejects_a_recycled_pid() {
    let fx = Fixture::new("reverify-reuse");
    let cand = scanned_candidate(&fx);
    // Same PID, new process: the kernel reused 4242 after the old server
    // exited. A starttime mismatch must fail closed, never signal.
    fx.proc(
        4242,
        "node",
        &["node", "scripts/e2e-harness.mjs", "serve", "1491"],
        'S',
        0,
        1,
        60,
        65_536,
    );
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_a_process_that_woke_up() {
    let fx = Fixture::new("reverify-woke");
    let cand = scanned_candidate(&fx);
    fx.proc(
        4242,
        "node",
        &["node", "scripts/e2e-harness.mjs", "serve", "1491"],
        'R',
        0,
        5,
        3 * DAY_SECS,
        65_536,
    );
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_a_process_that_gained_a_terminal() {
    let fx = Fixture::new("reverify-tty");
    let cand = scanned_candidate(&fx);
    fx.proc(
        4242,
        "node",
        &["node", "scripts/e2e-harness.mjs", "serve", "1491"],
        'S',
        34816,
        5,
        3 * DAY_SECS,
        65_536,
    );
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_a_cmdline_that_left_the_allowlist() {
    let fx = Fixture::new("reverify-exec");
    let cand = scanned_candidate(&fx);
    // Same PID/starttime, but the process exec'd into something the
    // operator never allowlisted. `node` alone matches no signature.
    fx.proc(
        4242,
        "node",
        &["node", "scripts/real-work.js"],
        'S',
        0,
        5,
        3 * DAY_SECS,
        65_536,
    );
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_a_process_that_burned_cpu() {
    let fx = Fixture::new("reverify-cpu");
    let cand = scanned_candidate(&fx);
    fx.proc(
        4242,
        "node",
        &["node", "scripts/e2e-harness.mjs", "serve", "1491"],
        'S',
        0,
        3600,
        3 * DAY_SECS,
        65_536,
    );
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_a_vanished_process() {
    let fx = Fixture::new("reverify-gone");
    let cand = scanned_candidate(&fx);
    fs::remove_dir_all(fx.root.join("4242")).expect("remove pid dir");
    assert!(!verify_candidate_for_reap(
        &fx.root,
        &cand,
        &policy(),
        TICKS
    ));
}

#[test]
fn reverification_rejects_pids_the_guard_must_never_signal() {
    let fx = Fixture::new("reverify-reserved");
    let mut cand = scanned_candidate(&fx);
    // PID 1 and the guard's own PID are refused even if every other
    // criterion matches: defence in depth against a crafted allowlist.
    for pid in [0, -7, 1, std::process::id() as i32] {
        cand.pid = pid;
        assert!(
            !verify_candidate_for_reap(&fx.root, &cand, &policy(), TICKS),
            "pid {pid} must never verify"
        );
    }
}

// --- Signal execution ----------------------------------------------------
// These spawn real short-lived children of the test process and terminate
// only those children (or PIDs that cannot exist). Nothing else on the
// host is signalled.

#[test]
fn terminate_refuses_reserved_and_own_pids() {
    for pid in [0, -1, 1, std::process::id() as i32] {
        assert!(
            matches!(terminate_process(pid), TerminateOutcome::Refused { .. }),
            "pid {pid} must be refused"
        );
    }
}

#[test]
fn terminate_reports_a_pid_that_cannot_exist() {
    // No kernel hands out PID i32::MAX, so this exercises the ESRCH path
    // with zero chance of signalling a stranger (no exit-and-reuse race).
    assert!(matches!(
        terminate_process(i32::MAX),
        TerminateOutcome::AlreadyGone
    ));
}

#[test]
fn terminate_ends_a_live_child_with_sigterm() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id() as i32;
    let outcome = terminate_process(pid);
    assert!(
        matches!(
            outcome,
            TerminateOutcome::Signalled {
                escalated_to_sigkill: false
            }
        ),
        "unexpected {outcome:?}"
    );
    let status = child.wait().expect("reap child");
    assert!(!status.success());
    // `sleep` installs no handler: it dies FROM the signal, it does not
    // exit after it.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(15));
    }
}

#[test]
fn terminate_escalates_to_sigkill_when_term_is_ignored() {
    // A single process that ignores SIGTERM must still die, via SIGKILL.
    // python3 is the only portable-enough TERM-ignorer; hosts without it
    // (minimal build sandboxes) skip instead of failing.
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("SKIP: no python3 to build a TERM-ignoring child");
        return;
    }
    // Readiness handshake: the child prints `ready` AFTER installing the
    // SIGTERM ignore, so the signal can never land during interpreter
    // startup (when the default disposition would still kill it).
    let mut child = std::process::Command::new("python3")
        .args([
            "-c",
            "import signal,time;signal.signal(signal.SIGTERM,signal.SIG_IGN);print('ready',flush=True);time.sleep(60)",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ignorer");
    let pid = child.id() as i32;
    {
        use std::io::BufRead;
        let stdout = child.stdout.as_mut().expect("piped stdout");
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read ready");
        assert_eq!(line.trim(), "ready");
    }
    let outcome = terminate_process(pid);
    assert!(
        matches!(
            outcome,
            TerminateOutcome::Signalled {
                escalated_to_sigkill: true
            }
        ),
        "unexpected {outcome:?}"
    );
    let _ = child.wait();
}

#[test]
fn auto_reap_kills_a_verified_candidate_and_records_the_kill() {
    // End to end across the seam: the fixture tree carries the *evidence*
    // (old, idle, allowlisted) while the PID is a real live child of this
    // test. Verify reads the fixture; terminate signals the child.
    let fx = Fixture::new("auto-reap-e2e");
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id() as i32;
    fx.proc(
        pid,
        "sleep",
        &["sleep", "vite-fixture"],
        'S',
        0,
        5,
        3 * DAY_SECS,
        1024,
    );
    let found = fx.default_scan();
    assert_eq!(found.len(), 1);
    let reaped = auto_reap_stale_servers(&fx.root, &policy(), &found, TICKS);
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].pid, pid);
    assert!(
        matches!(reaped[0].outcome, Some(TerminateOutcome::Signalled { .. })),
        "unexpected {:?}",
        reaped[0].outcome
    );
    let status = child.wait().expect("reap child");
    assert!(!status.success());
}

#[test]
fn auto_reap_skips_a_candidate_that_vanished_after_the_scan() {
    let fx = Fixture::new("auto-reap-stale");
    let cand = scanned_candidate(&fx);
    fs::remove_dir_all(fx.root.join("4242")).expect("remove pid dir");
    let reaped = auto_reap_stale_servers(&fx.root, &policy(), &[cand], TICKS);
    assert_eq!(reaped.len(), 1);
    // Recorded, not silently dropped -- but nothing was signalled.
    assert_eq!(reaped[0].outcome, None);
    assert!(!reaped[0].verified);
}

#[test]
fn an_abandoned_dev_server_is_reported() {
    let fx = Fixture::new("reports-abandoned");
    fx.abandoned_server(
        4242,
        "node",
        &["node", "node_modules/.bin/vite", "dev", "--port", "5173"],
    );
    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "the server is reported: {found:?}");
    assert_eq!(found[0].pid, 4242);
    assert_eq!(found[0].idle_hours, 72, "three days idle");
    assert_eq!(found[0].cpu_seconds, 5);
    assert_eq!(found[0].rss_mb, 64);
    assert!(found[0].args.contains("vite"), "args retained: {found:?}");
    assert!(!found[0].args.contains('\0'), "cmdline is display-ready");
}

#[test]
fn a_process_with_a_controlling_terminal_is_never_reported() {
    // The decisive filter. A parked shell, an editor, or a `pi` session in a
    // tmux pane has a tty and must stay invisible no matter how old it is.
    let fx = Fixture::new("tty-protected");
    fx.proc(
        900,
        "zsh",
        &["zsh", "-c", "npm run test"],
        'S',
        34816,
        5,
        30 * DAY_SECS,
        9_000,
    );
    assert!(
        fx.default_scan().is_empty(),
        "a tty-attached process is never a reap candidate"
    );
}

#[test]
fn a_busy_process_is_never_reported() {
    // Ten days old and terminal-less, but it has done real work.
    let fx = Fixture::new("busy-exempt");
    fx.proc(
        901,
        "node",
        &["node", "vite", "dev"],
        'S',
        0,
        600,
        10 * DAY_SECS,
        65_536,
    );
    assert!(
        fx.default_scan().is_empty(),
        "high lifetime CPU means in use, not abandoned"
    );
}

#[test]
fn a_young_process_is_never_reported() {
    let fx = Fixture::new("too-young");
    // Idle and terminal-less, but only 20 minutes old.
    fx.proc(
        902,
        "node",
        &["node", "vite", "dev"],
        'S',
        0,
        1,
        20 * 60,
        65_536,
    );
    assert!(fx.default_scan().is_empty(), "a fresh server is not dead");
}

#[test]
fn a_non_allowlisted_process_is_never_reported() {
    // Old, idle, no tty -- but it is not on the signature allowlist, so
    // there is no evidence it is disposable infrastructure.
    let fx = Fixture::new("not-allowlisted");
    fx.proc(
        903,
        "rsync",
        &["rsync", "-a", "/home/dracon/backup/"],
        'S',
        0,
        2,
        20 * DAY_SECS,
        1_024,
    );
    assert!(
        fx.default_scan().is_empty(),
        "the allowlist is what makes this safe"
    );
}

#[test]
fn an_exempt_name_is_never_reported() {
    let fx = Fixture::new("exempt");
    fx.abandoned_server(904, "chrome", &["/usr/bin/chromium", "--headless"]);
    let with_exempt = ReapPolicy {
        exempt_names: vec!["chromium".to_string()],
        ..ReapPolicy::default()
    };
    assert!(
        fx.scan(&with_exempt).is_empty(),
        "the shared exempt list keeps named processes out"
    );
}

#[test]
fn a_running_process_is_never_reported() {
    // Idle-looking CPU history but currently on-CPU: state R is work.
    let fx = Fixture::new("on-cpu");
    fx.proc(
        905,
        "node",
        &["node", "vite", "dev"],
        'R',
        0,
        1,
        5 * DAY_SECS,
        65_536,
    );
    assert!(fx.default_scan().is_empty(), "an R process is busy");
}

#[test]
fn non_process_procfs_entries_are_ignored() {
    let fx = Fixture::new("procfs-noise");
    for dir in ["self", "net", "sys", "fs", "meminfo:broken"] {
        fs::create_dir_all(fx.root.join(dir)).expect("noise dir");
    }
    fx.abandoned_server(906, "node", &["node", "vite", "dev"]);
    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "only the real pid dir is classified");
    assert_eq!(found[0].pid, 906);
}

#[test]
fn a_vanished_process_does_not_break_the_scan() {
    // A pid directory with no stat is a process that exited mid-scan.
    let fx = Fixture::new("vanished");
    fs::create_dir_all(fx.root.join("7000")).expect("empty pid dir");
    fx.abandoned_server(7001, "node", &["node", "vite", "dev"]);
    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "the survivor is still reported");
    assert_eq!(found[0].pid, 7001);
}

#[test]
fn malformed_stat_is_skipped_rather_than_panicking() {
    let fx = Fixture::new("malformed");
    let dir = fx.root.join("8000");
    fs::create_dir_all(&dir).expect("pid dir");
    fs::write(dir.join("stat"), "garbage without a comm field").expect("stat");
    fx.abandoned_server(8001, "node", &["node", "vite", "dev"]);
    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "garbage is skipped, the scan continues");
}

#[test]
fn a_comm_containing_spaces_and_parens_still_parses() {
    // The kernel allows spaces and parens in comm, which is why the parser
    // anchors on the last ')'. A naive whitespace split gets this wrong.
    let fx = Fixture::new("odd-comm");
    let dir = fx.root.join("8100");
    fs::create_dir_all(&dir).expect("pid dir");
    let stat = format!(
        "8100 (weird (name) here) S 1224 8100 8100 0 0 -1 4194304 0 0 0 {u} 0 0 0 20 0 1 0 \
         {st} 0 0 0 0 0 0 0 0 0 0 0 0 17 2 0 0 0 0 0",
        u = 5 * TICKS,
        st = (10 * DAY_SECS - 3 * DAY_SECS) * TICKS,
    );
    fs::write(dir.join("stat"), stat).expect("stat");
    fs::write(dir.join("comm"), "weird (name) here\n").expect("comm");
    fs::write(dir.join("cmdline"), b"node\0vite\0dev\0").expect("cmdline");
    fs::write(dir.join("status"), "Name:\tweird\nVmRSS:\t1024 kB\n").expect("status");
    fs::write(dir.join("cgroup"), format!("0::{TEST_SCOPE}\n")).expect("cgroup");

    let found = fx.default_scan();
    assert_eq!(found.len(), 1, "an odd comm still classifies: {found:?}");
    assert_eq!(found[0].comm, "weird (name) here");
    assert_eq!(found[0].idle_hours, 72);
}

#[test]
fn results_are_ordered_by_rss_then_pid() {
    // Stable ordering makes consecutive guard reports comparable.
    let fx = Fixture::new("ordering");
    fx.proc(
        500,
        "node",
        &["node", "vite"],
        'S',
        0,
        1,
        3 * DAY_SECS,
        1_000,
    );
    fx.proc(
        501,
        "node",
        &["node", "vite"],
        'S',
        0,
        1,
        3 * DAY_SECS,
        9_000,
    );
    fx.proc(
        502,
        "node",
        &["node", "vite"],
        'S',
        0,
        1,
        3 * DAY_SECS,
        9_000,
    );
    let found = fx.default_scan();
    let pids: Vec<i32> = found.iter().map(|c| c.pid).collect();
    assert_eq!(
        pids,
        vec![501, 502, 500],
        "rss desc, then pid asc: {pids:?}"
    );
}

#[test]
fn the_cpu_ceiling_is_inclusive() {
    // Exactly at the limit is idle; one second over is not. An off-by-one
    // here would either hide real candidates or admit a busy one.
    let fx = Fixture::new("cpu-boundary");
    fx.proc(
        601,
        "node",
        &["node", "vite"],
        'S',
        0,
        60,
        3 * DAY_SECS,
        1_000,
    );
    fx.proc(
        602,
        "node",
        &["node", "vite"],
        'S',
        0,
        61,
        3 * DAY_SECS,
        1_000,
    );
    let found = fx.default_scan();
    let pids: Vec<i32> = found.iter().map(|c| c.pid).collect();
    assert_eq!(pids, vec![601], "60s is idle, 61s is not: {pids:?}");
}

#[test]
fn the_idle_floor_is_inclusive() {
    let fx = Fixture::new("idle-boundary");
    fx.proc(
        701,
        "node",
        &["node", "vite"],
        'S',
        0,
        1,
        DAY_SECS - 60,
        1_000,
    );
    fx.proc(
        702,
        "node",
        &["node", "vite"],
        'S',
        0,
        1,
        DAY_SECS + 60,
        1_000,
    );
    let found = fx.default_scan();
    let pids: Vec<i32> = found.iter().map(|c| c.pid).collect();
    assert_eq!(pids, vec![702], "23h59m is too young, 24h01m qualifies");
}

#[test]
fn a_widened_allowlist_matches_a_new_signature() {
    // The allowlist is operator-owned; adding a signature widens the report
    // and nothing else.
    let fx = Fixture::new("custom-signature");
    fx.proc(
        801,
        "mytool",
        &["mytool", "--serve"],
        'S',
        0,
        2,
        4 * DAY_SECS,
        2_048,
    );
    assert!(fx.default_scan().is_empty(), "not on the default allowlist");
    let custom = ReapPolicy {
        signatures: vec!["mytool --serve".to_string()],
        ..ReapPolicy::default()
    };
    let found = fx.scan(&custom);
    assert_eq!(found.len(), 1, "the custom signature matches");
    assert_eq!(found[0].signature, "mytool --serve");
}

#[test]
fn a_missing_proc_root_reports_nothing() {
    let missing = std::env::temp_dir().join("dracon-reap-test-does-not-exist");
    let _ = fs::remove_dir_all(&missing);
    assert!(
        scan_reap_candidates(&missing, &policy(), 0, 0, TICKS).is_empty(),
        "an unreadable proc root degrades to an empty report"
    );
}

#[test]
fn boot_time_is_read_from_the_proc_stat_marker() {
    let fx = Fixture::new("btime");
    fs::write(fx.root.join("stat"), "cpu  1 2 3\nbtime 1700000000\n").expect("stat");
    assert_eq!(read_boot_time(&fx.root), Some(1_700_000_000));
    fs::write(fx.root.join("stat"), "cpu  1 2 3\n").expect("stat");
    assert_eq!(read_boot_time(&fx.root), None, "no btime, no clock");
    assert_eq!(read_boot_time(Path::new("/nonexistent-proc")), None);
}

#[test]
fn elapsed_never_underflows_or_divides_by_zero() {
    // A zero clock divisor or a starttime in the future must not panic;
    // both just mean "not old enough".
    assert_eq!(elapsed_secs(0, 0, 100, 200), 0, "zero ticks divisor");
    assert_eq!(
        elapsed_secs(1_000_000, TICKS, 100, 200),
        0,
        "start in the future"
    );
    assert_eq!(
        elapsed_secs(0, TICKS, 100, 200),
        100,
        "starttime 0 means it started at boot, so age is now - boot"
    );
}

// --- Pressure-gated orphan scan --------------------------------------------
// The 24h auto-reap floor cannot catch a runaway whose owner just died
// (2026-10-04: an 8G orphaned `bun test`, 10 min old, parent reparented
// to systemd). Under memory pressure the guard may kill orphans with NO
// age/CPU/state gates — but only when ALL of these hold: allowlisted
// signature, parent is init/systemd (owner dead), no controlling
// terminal (a disowned tmux job keeps its tty), not exempt.

/// A hot young orphan: RUNNING, 1h of CPU, 10 min old — the exact shape
/// the age-gated scan refuses and the pressure scan must catch.
fn hot_orphan(fx: &Fixture, pid: i32) {
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        pid,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'R',
        0,
        3600,
        600,
        8_388_608,
    );
}

#[test]
fn pressure_scan_finds_a_hot_young_orphan() {
    let fx = Fixture::new("orphan-hot");
    hot_orphan(&fx, 4242);
    let found = fx.orphan_scan(&policy());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].pid, 4242);
    assert_eq!(found[0].signature, "bun test");
}

/// The idle agent-runtime DAEMONS are reclaimable: the `opencode serve
/// --service` background service and the cline hub daemon were the
/// 2026-11-12 residue — parent-dead, terminal-less, idle for days, and
/// unmatched by any signature, so nothing could reclaim them.
#[test]
fn pressure_scan_finds_an_idle_agent_runtime_daemon() {
    let fx = Fixture::new("orphan-opencode-service");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        "opencode",
        &["opencode", "serve", "--service"],
        'S',
        0,
        308_361,
        2_700_000,
        237_640,
    );
    let found = fx.orphan_scan(&policy());
    assert_eq!(found.len(), 1, "the idle service daemon is reclaimable");
    assert_eq!(found[0].pid, 4242);
}

/// The INTERACTIVE form of the same runtime must never match: an
/// `opencode` session on a terminal is the operator's own work.
#[test]
fn pressure_scan_never_matches_an_interactive_agent_session() {
    let fx = Fixture::new("orphan-opencode-interactive");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        "opencode",
        &["opencode"],
        'S',
        0,
        308_361,
        2_700_000,
        237_640,
    );
    assert!(
        fx.orphan_scan(&policy()).is_empty(),
        "the interactive runtime form is not the daemon signature"
    );
}

/// The cline hub daemon is the other idle agent-runtime daemon of the
/// 2026-11-12 residue (15 days old, parent-dead, terminal-less).
#[test]
fn pressure_scan_finds_the_idle_cline_hub_daemon() {
    let fx = Fixture::new("orphan-cline-hub");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        ".cline",
        &[".cline", "--cline-hub-daemon", "--cwd", "/home/dracon"],
        'S',
        0,
        343_788,
        15_000_000,
        33_192,
    );
    let found = fx.orphan_scan(&policy());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].pid, 4242);
}

#[test]
fn pressure_scan_keeps_processes_with_live_parents() {
    let fx = Fixture::new("orphan-live-parent");
    fx.fake_parent(9000, "pi");
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'R',
        0,
        3600,
        600,
        1024,
    );
    assert!(fx.orphan_scan(&policy()).is_empty());
}

#[test]
fn pressure_scan_keeps_processes_with_vanished_parents() {
    let fx = Fixture::new("orphan-no-parent");
    // No parent dir at all: the ppid is stale (exit-and-reuse race) or
    // unreadable. Fail closed — an unprovable parent is not an orphan.
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'R',
        0,
        3600,
        600,
        1024,
    );
    assert!(fx.orphan_scan(&policy()).is_empty());
}

#[test]
fn pressure_scan_keeps_terminal_attached_processes() {
    let fx = Fixture::new("orphan-tty");
    fx.fake_parent(9000, "systemd");
    // Reparented to systemd but still holding a tty: a disowned shell
    // job, not an abandoned run — the tty is the operator's handle.
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        34816,
        5,
        600,
        1024,
    );
    assert!(fx.orphan_scan(&policy()).is_empty());
}

#[test]
fn pressure_scan_keeps_non_allowlisted_and_exempt_processes() {
    let fx = Fixture::new("orphan-allowlist");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(4242, 9000, "sleep", &["sleep", "600"], 'S', 0, 5, 600, 1024);
    assert!(fx.orphan_scan(&policy()).is_empty());
    let mut exempt = policy();
    exempt.exempt_names = vec!["bun".to_string()];
    let fx = Fixture::new("orphan-exempt");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        0,
        5,
        600,
        1024,
    );
    assert!(fx.orphan_scan(&exempt).is_empty());
}

/// CHANGED 2026-10-23: an exempt entry names an EXECUTABLE, not a
/// command-line fragment.
///
/// The reaper used to match an exempt entry as a substring of the whole
/// command line, so the token `chrome` matched
/// `--user-data-dir=/tmp/puppeteer_dev_chrome_profile-*` and every
/// Puppeteer test browser was exempt — invisible to the guard before any
/// other gate ran. The match is now on the executable name, exactly as
/// the renice path has always done it.
#[test]
fn an_exempt_entry_names_an_executable_not_a_command_line_fragment() {
    let fx = Fixture::new("orphan-exempt-fragment");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        "chromium",
        &[
            "chromium",
            "--headless=new",
            "--user-data-dir=/tmp/puppeteer_dev_chrome_profile-abc",
        ],
        'S',
        0,
        5,
        600,
        1024,
    );
    // A fragment entry does not exempt it any more...
    let mut fragment = policy();
    fragment.exempt_names = vec!["chrome".to_string()];
    assert!(
        !fx.orphan_scan(&fragment).is_empty(),
        "a fragment entry must not exempt a test browser"
    );
    // ... but the executable name does.
    let mut by_name = policy();
    by_name.exempt_names = vec!["chromium".to_string()];
    assert!(
        fx.orphan_scan(&by_name).is_empty(),
        "the executable name must still exempt it"
    );
}

/// CHROMIUM REWRITES ITS OWN ARGV, so `/proc/<pid>/cmdline` comes back for
/// a Chrome process as ONE NUL-free blob rather than as NUL-separated
/// fields. The executable name must still come out right — otherwise the
/// operator's own Chrome silently stops being exempt, which is the exact
/// protection the exempt list exists to provide.
#[test]
fn a_rewritten_argv_still_yields_the_executable_name() {
    // What a Chrome process's cmdline actually looks like: one blob, the
    // binary path followed by every argument, with no NUL anywhere.
    let blob = "/nix/store/x/google-chrome-149.0.7827.200/share/google/chrome/chrome \
                --ozone-platform=x11 --headless=new --user-data-dir=/tmp/profile-123 about:blank";
    assert_eq!(cmdline_executable(blob), "chrome");

    // A normal, NUL-separated command line is unchanged by this.
    assert_eq!(
        cmdline_executable("/usr/bin/chromium\0--headless=new\0--no-sandbox\0"),
        "chromium"
    );
}

/// The executable name is read from `/proc/<pid>/exe` when it can be, so
/// it is right even when the command line has been rewritten. The symlink
/// is the authoritative answer.
#[test]
fn the_executable_name_comes_from_the_exe_symlink_when_there_is_one() {
    let fx = Fixture::new("exe-symlink");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        4242,
        9000,
        "chrome",
        // A rewritten blob: the name is only recoverable from the exe link.
        &["/nix/store/x/google-chrome/share/google/chrome/chrome --ozone-platform=x11"],
        'S',
        0,
        5,
        600,
        1024,
    );
    fx.exe_symlink(
        4242,
        "/nix/store/x/google-chrome/share/google/chrome/chrome",
    );

    let mut exempt = policy();
    exempt.exempt_names = vec!["chrome".to_string()];
    assert!(
        fx.orphan_scan(&exempt).is_empty(),
        "the exe symlink must name the executable, so 'chrome' exempts it"
    );
}

#[test]
fn pressure_scan_never_returns_reserved_or_own_pids() {
    let fx = Fixture::new("orphan-reserved");
    fx.fake_parent(9000, "systemd");
    fx.proc_owned(
        1,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        0,
        5,
        600,
        1024,
    );
    let me = std::process::id() as i32;
    fx.proc_owned(
        me,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        0,
        5,
        600,
        1024,
    );
    assert!(fx.orphan_scan(&policy()).is_empty());
}

#[test]
fn parent_comm_check_fails_closed() {
    let fx = Fixture::new("orphan-comm");
    assert!(!parent_comm_is_systemd(&fx.root, 9000));
    fx.fake_parent(9000, "systemd");
    assert!(parent_comm_is_systemd(&fx.root, 9000));
    fx.fake_parent(9001, "bash");
    assert!(!parent_comm_is_systemd(&fx.root, 9001));
}

fn scanned_orphan(fx: &Fixture) -> ReapCandidate {
    hot_orphan(fx, 4242);
    let found = fx.orphan_scan(&policy());
    assert_eq!(found.len(), 1, "fixture must scan as exactly one orphan");
    found.into_iter().next().unwrap()
}

#[test]
fn orphan_reverification_accepts_a_hot_unchanged_orphan() {
    // R state, 1h CPU, 10 min old: the idle verifier would refuse all
    // three; the orphan verifier must accept (orphanhood is the proof).
    let fx = Fixture::new("orphan-reverify-ok");
    let cand = scanned_orphan(&fx);
    assert!(verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn orphan_reverification_rejects_a_recycled_pid() {
    let fx = Fixture::new("orphan-reverify-reuse");
    let cand = scanned_orphan(&fx);
    // Same PID, new process under the same init: starttime differs.
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        0,
        1,
        60,
        1024,
    );
    assert!(!verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn orphan_reverification_rejects_a_reparented_pid() {
    let fx = Fixture::new("orphan-reverify-parent");
    let cand = scanned_orphan(&fx);
    // Same PID/starttime, but the parent is live again (adoption edge):
    // not an orphan anymore, not our kill.
    fx.fake_parent(9000, "pi");
    assert!(!verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn pressure_orphan_end_to_end_against_a_real_orphan() {
    // Production-path proof across the live seam: spawn a TRUE orphan
    // (reparented to init/systemd, no tty, allowlisted marker), run the
    // REAL scan + verify + terminate against /proc, and assert it dies
    // recorded. The only thing not exercised is the 3-line pressure gate
    // in check_memory_pressure (trivially readable; sustained pressure
    // cannot be faked in a unit test).
    //
    // Environment-dependent: needs setsid(1) and an init-shaped parent
    // (comm `systemd`). Minimal build sandboxes have neither — skip
    // there instead of failing. Genuine skips return in seconds; the
    // duration tripwire below turns a 60s silent skip (orphan never
    // detached, marker slept its whole life) into a failure.
    let t0 = std::time::Instant::now();
    if std::process::Command::new("setsid")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("SKIP: no setsid to build a real orphan");
        return;
    }
    let marker_dir =
        std::env::temp_dir().join(format!("pressure-smoke-marker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&marker_dir);
    std::fs::create_dir_all(&marker_dir).expect("marker dir");
    let script = marker_dir.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 60\n").expect("marker script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Double-fork away: sh backgrounds setsid and exits at once, so the
    // script reparents past this live test to the session subreaper
    // (systemd). A bare `exec setsid` does NOT fork (the child is no
    // group leader), so the script would stay ours and the scan would
    // find nothing — that shape silently SKIPs, which is exactly what a
    // 60s "pass" means. This shape must finish in ~2s; slower means the
    // orphan never detached.
    let mut launcher = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "setsid {} </dev/null >/dev/null 2>&1 &",
            script.display()
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn launcher");
    let _ = launcher.wait();
    let policy = ReapPolicy {
        signatures: vec![marker_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()],
        ..ReapPolicy::default()
    };
    // Poll for the orphan to appear reparented (setsid + reparent lag).
    let mut found = Vec::new();
    for _ in 0..50 {
        found = scan_pressure_orphans(std::path::Path::new("/proc"), &policy, 0, u64::MAX, TICKS);
        if !found.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if found.is_empty() {
        eprintln!("SKIP: no systemd-shaped parent in this environment");
        let _ = std::fs::remove_dir_all(&marker_dir);
        return;
    }
    assert_eq!(found.len(), 1, "exactly the marker must match");
    let pid = found[0].pid;
    let reaped = reap_pressure_orphans(std::path::Path::new("/proc"), &policy, &found, TICKS);
    assert_eq!(reaped.len(), 1);
    assert!(reaped[0].verified);
    assert!(
        matches!(reaped[0].outcome, Some(TerminateOutcome::Signalled { .. })),
        "unexpected {:?}",
        reaped[0].outcome
    );
    // The marker is gone (SIGTERM): poll for disappearance since init
    // needs a moment to reap the zombie. The orphaned sleep grandchild
    // (which never matched the marker) exits on its own within a minute.
    let mut gone = false;
    for _ in 0..50 {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(gone, "marker script must be dead");
    let _ = std::fs::remove_dir_all(&marker_dir);
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(30),
        "t0+{:?}: orphan never detached (see double-fork comment)",
        t0.elapsed()
    );
}

#[test]
fn orphan_reverification_rejects_a_gained_terminal() {
    let fx = Fixture::new("orphan-reverify-tty");
    let cand = scanned_orphan(&fx);
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        34816,
        3600,
        600,
        1024,
    );
    assert!(!verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

// --- ADDED 2026-10-08 (audit F120): the pass budget -------------------------

#[test]
fn reap_budget_defers_candidates_past_the_budget() {
    // A zero budget means every candidate is deferred without a verify or a
    // signal: the pass must never overrun the blocking thread on a large
    // population. Deferred candidates are still RECORDED (skipped, not
    // signalled) so the operator's table and the journal both show them.
    let fx = Fixture::new("reap-budget");
    let a = scanned_candidate(&fx);
    let b = scanned_candidate(&fx);
    let reaped = reap_verified_candidates(
        &fx.root,
        &policy(),
        &[a, b],
        TICKS,
        verify_candidate_for_reap,
        "reap",
        std::time::Duration::ZERO,
    );
    assert_eq!(
        reaped.len(),
        2,
        "deferred candidates must still be recorded"
    );
    for r in &reaped {
        assert!(!r.verified, "a deferred candidate must never be signalled");
        assert_eq!(r.outcome, None);
    }
}

#[test]
fn reap_budget_still_processes_a_candidate_within_the_budget() {
    // The budget must not disable the pass when time remains: a generous
    // budget behaves exactly like the pre-F120 path (one verified kill).
    let fx = Fixture::new("reap-budget-room");
    let cand = scanned_candidate(&fx);
    let reaped = reap_verified_candidates(
        &fx.root,
        &policy(),
        &[cand],
        TICKS,
        verify_candidate_for_reap,
        "reap",
        std::time::Duration::from_secs(60),
    );
    assert_eq!(reaped.len(), 1);
    assert!(reaped[0].verified);
}

// --- ADDED 2026-10-09 (audit F124): disposition must distinguish the
// two `outcome: None` reasons. Before this they were byte-identical
// records, so the audit trail could not tell "deferred, re-scanned next
// pass" (and possibly signalled later) from "no longer verifies,
// permanently dropped". ---------------------------------------------

#[test]
fn deferred_and_not_verified_are_distinguishable_records() {
    let fx = Fixture::new("reap-disposition");

    // (a) budget-deferred: zero budget, verify never runs.
    let a = scanned_candidate(&fx);
    let b = scanned_candidate(&fx);
    let reaped = reap_verified_candidates(
        &fx.root,
        &policy(),
        &[a, b],
        TICKS,
        verify_candidate_for_reap,
        "reap",
        std::time::Duration::ZERO,
    );
    assert_eq!(reaped.len(), 2);
    for r in &reaped {
        assert_eq!(r.disposition, ReapDisposition::Deferred);
        assert!(!r.verified);
        assert_eq!(r.outcome, None);
    }

    // (b) no-longer-verifies: the candidate gained a terminal between the
    // scan and the kill, so re-verification refuses it.
    let fx = Fixture::new("reap-disposition-stale");
    let cand = scanned_candidate(&fx);
    fx.proc_owned(
        4242,
        9000,
        "bun",
        &["bun", "test", "src/lib"],
        'S',
        34816,
        3600,
        600,
        1024,
    );
    let reaped = reap_verified_candidates(
        &fx.root,
        &policy(),
        &[cand],
        TICKS,
        verify_candidate_for_reap,
        "reap",
        std::time::Duration::from_secs(60),
    );
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].disposition, ReapDisposition::NotVerified);

    // The two records must NOT be equal — that was the defect.
    assert_ne!(reaped[0].disposition, ReapDisposition::Deferred);
}

#[test]
fn signalled_disposition_is_reported_for_a_verified_kill() {
    // A verified kill must say Signalled, so the table can render
    // "deferred to next pass" only for the budget path.
    let fx = Fixture::new("reap-disposition-kill");
    let cand = scanned_candidate(&fx);
    let reaped = reap_verified_candidates(
        &fx.root,
        &policy(),
        &[cand],
        TICKS,
        // Always-verify stub keeps this hermetic (no real process).
        |_, _, _, _| true,
        "reap",
        std::time::Duration::from_secs(60),
    );
    assert_eq!(reaped.len(), 1);
    assert!(
        reaped[0].verified,
        "the always-verify stub must pass the gate"
    );
    assert_eq!(reaped[0].disposition, ReapDisposition::Signalled);
}

// --- 2026-11-14: orphanhood is not abandonment -------------------------------
// The pressure pass killed `wave11-micro1-sync.service` (`bun …/x.mjs`,
// parent = systemd because it IS the service's main process) ~3000 times,
// and killed agents' background servers whose `bash -c` wrapper had exited
// while the agent in the same tmux pane was still using them.

const SERVICE_CGROUP: &str =
    "/user.slice/user-1000.slice/user@1000.service/app.slice/wave11-micro1-sync.service";

impl Fixture {
    fn set_cgroup(&self, pid: i32, path: &str) {
        let dir = self.root.join(pid.to_string());
        fs::create_dir_all(&dir).expect("pid dir");
        fs::write(dir.join("cgroup"), format!("0::{path}\n")).expect("cgroup");
    }

    /// A live tmux pane: the pane shell (tty-attached) sits in `TEST_SCOPE`
    /// with the tmux server — a live, non-init parent — outside it.
    fn live_pane_shell(&self, shell_pid: i32) {
        self.fake_parent(7000, "tmux: server");
        self.set_cgroup(
            7000,
            "/user.slice/user-1000.slice/user@1000.service/app.slice/tmux-main.service",
        );
        self.proc_owned(
            shell_pid,
            7000,
            "zsh",
            &["-zsh"],
            'S',
            34_816,
            1,
            3600,
            4096,
        );
    }
}

#[test]
fn a_supervised_service_main_process_is_never_a_pressure_orphan() {
    let fx = Fixture::new("orphan-service");
    fx.fake_parent(1224, "systemd");
    fx.proc_owned(
        4300,
        1224,
        "bun",
        &["/home/u/.bun/bin/bun", "scripts/sync.mjs"],
        'S',
        0,
        1,
        30,
        200_000,
    );
    fx.set_cgroup(4300, SERVICE_CGROUP);
    assert!(
        fx.orphan_scan(&policy()).is_empty(),
        "a service's main process has a live owner: systemd"
    );
}

#[test]
fn a_supervised_service_is_never_reaped_on_the_age_gated_path() {
    let fx = Fixture::new("stale-service");
    fx.abandoned_server(4301, "litestream", &["litestream", "replicate"]);
    fx.set_cgroup(4301, "/system.slice/litestream.service");
    assert!(fx.default_scan().is_empty());
}

#[test]
fn a_supervised_service_veto_holds_at_kill_time() {
    let fx = Fixture::new("orphan-service-reverify");
    let cand = scanned_orphan(&fx);
    fx.set_cgroup(cand.pid, SERVICE_CGROUP);
    assert!(!verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn an_orphan_in_a_live_session_is_active_work_not_a_leftover() {
    // `bash -c 'vite &'` exited, so vite is parent-dead — but the pane
    // (and the agent in it) is alive in the same scope.
    let fx = Fixture::new("orphan-live-session");
    fx.live_pane_shell(7100);
    hot_orphan(&fx, 4242);
    assert!(
        fx.orphan_scan(&policy()).is_empty(),
        "the launching session is alive"
    );
}

#[test]
fn an_orphan_whose_session_is_gone_is_still_reaped_under_pressure() {
    // Same scope, but the pane is closed: nothing in the scope has a live
    // outside parent. This is the shape the pass exists for.
    let fx = Fixture::new("orphan-dead-session");
    hot_orphan(&fx, 4242);
    // A child of the orphan in the same scope does not anchor it.
    fx.proc_owned(
        4243,
        4242,
        "bun",
        &["bun", "test", "worker"],
        'S',
        0,
        1,
        600,
        1024,
    );
    let found = fx.orphan_scan(&policy());
    assert_eq!(found.iter().map(|c| c.pid).collect::<Vec<_>>(), vec![4242]);
}

#[test]
fn a_session_that_comes_back_is_rechecked_at_kill_time() {
    let fx = Fixture::new("orphan-session-reverify");
    let cand = scanned_orphan(&fx);
    assert!(verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
    fx.live_pane_shell(7100);
    assert!(!verify_orphan_for_reap(&fx.root, &cand, &policy(), TICKS));
}

#[test]
fn an_unreadable_cgroup_fails_closed() {
    let fx = Fixture::new("orphan-no-cgroup");
    hot_orphan(&fx, 4242);
    fs::remove_file(fx.root.join("4242").join("cgroup")).expect("rm cgroup");
    assert!(fx.orphan_scan(&policy()).is_empty());
}

#[test]
fn a_cpu_cap_is_refused_for_a_live_session_and_allowed_for_an_abandoned_one() {
    let live = Fixture::new("cap-live-session");
    live.live_pane_shell(7100);
    hot_orphan(&live, 4242);
    // Neither the shell nor a parent-dead background job in its pane.
    for pid in [7100, 4242] {
        let err = crate::cpu_limit::refuse_live_session(&live.root, pid).unwrap_err();
        assert!(err.contains("live session"), "{err}");
    }

    let gone = Fixture::new("cap-abandoned-session");
    hot_orphan(&gone, 4242);
    assert_eq!(
        crate::cpu_limit::refuse_live_session(&gone.root, 4242),
        Ok(())
    );
    // Unreadable cgroup: nothing is proven, so nothing is capped.
    assert!(crate::cpu_limit::refuse_live_session(&gone.root, 999_999).is_err());
}
