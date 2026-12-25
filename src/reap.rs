//! Report-only detection of abandoned dev/test processes.
//!
//! Test runs launch dev servers (`vite`, `eve web`, Playwright/Chromium,
//! `bun run <script>`) as children. When the run is killed rather than
//! completing -- a `timeout` deadline, a SIGKILL, a crashed agent -- those
//! children are reparented to `systemd --user` and keep listening forever.
//! Nothing reaps them, so every interrupted run adds another layer.
//!
//! This module finds them and *reports* them. By default the report is
//! the whole story: a diagnostic that can end a process is a different
//! tool with a different blast radius, and the guard never ends anything
//! unless the operator explicitly opts in with `reap_stale_dev_servers`
//! (age-gated) or `reap_orphans_on_pressure` (memory-pressure orphanhood
//! proof, no age/CPU/state gates). With an opt-in set, the same candidates
//! are re-verified live at kill time (every scan criterion plus a
//! starttime check against PID reuse) and then SIGTERMed, escalating to
//! SIGKILL. The output is a worklist a human decides on -- or, under an
//! opt-in, the audit trail of what the guard decided.
//!
//! Every criterion below is a precondition for reporting, and each one
//! exists to rule out a live interactive session:
//!
//! - state `S` (sleeping) -- a process on-CPU is doing work, not abandoned
//! - `tty_nr == 0` -- no controlling terminal, so no shell or tmux pane
//!   owns it. This is the single most important filter: it is what keeps
//!   idle-but-real work (a parked editor, a background `pi` session) out
//!   of the report.
//! - near-zero lifetime CPU -- idle by measurement, not by assumption
//! - long uptime -- abandoned, not young
//! - an explicit allowlist signature -- never a generic "old process"
//!
//! The allowlist is the operator's: a process is only ever a candidate
//! because its command line matches a signature they configured.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Defaults for the reporting thresholds. `min_idle_hours` is the floor
/// for "abandoned" -- a dev server that has been idle for a day is not
/// something anybody is about to look at.
pub(crate) const DEFAULT_REAP_REPORT_MIN_IDLE_HOURS: u64 = 24;

/// Lifetime CPU, in seconds, at or below which a process counts as idle.
/// A day-old server that burned 5s of CPU at startup is idle; one that
/// served requests all day is not.
pub(crate) const DEFAULT_REAP_REPORT_MAX_CPU_SECONDS: u64 = 60;

/// Signatures that mark a process as disposable test/dev infrastructure.
/// Comma-separated in the TOML. Deliberately specific: the default is
/// narrow enough that a shell, an editor, or an agent session can never
/// match by accident.
///
/// ADDED 2026-11-13: the idle agent-runtime DAEMONS. These are the
/// service forms of the agent runtimes — the `opencode serve --service`
/// background service and the cline hub daemon — NOT the interactive
/// sessions (which are tty-attached and are excluded by the terminal-less
/// rule every orphan path already applies).
///
/// They were the 2026-11-12 residue: a 2.7-day-old `opencode serve
/// --service` and a 15-day-old cline hub daemon, both parent-dead
/// (reparented to `systemd --user`), both terminal-less, both idle, and
/// neither reclaimable because no signature matched them. They are
/// narrow enough that the interactive forms cannot match: `opencode
/// serve --service` only appears on the service command line, and
/// `--cline-hub-daemon` only on the daemon's.
///
/// Neither qualifies for the age-gated path (`reap_stale_dev_servers`
/// requires <= 60 s lifetime CPU, and these have thousands of seconds),
/// so they are reclaimed ONLY under memory pressure, by orphanhood.
pub(crate) const DEFAULT_REAP_REPORT_SIGNATURES: &str =
    "eve web,vite,playwright,chromium,bun run,bun test,npm run test,.mjs,litestream,stub-auth-api,opencode serve --service,--cline-hub-daemon";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReapPolicy {
    pub(crate) min_idle_hours: u64,
    pub(crate) max_cpu_seconds: u64,
    pub(crate) signatures: Vec<String>,
    pub(crate) exempt_names: Vec<String>,
    /// ADDED 2026-10-22: the resident-plus-swapped footprint floor for the
    /// forgotten-orphan pass. The other passes do not weigh a process; this
    /// one is about the heavy ones, and the floor is what decides which.
    pub(crate) forgotten_footprint_mb: u64,
    /// ADDED 2026-10-23: the resident-plus-swapped footprint floor for a
    /// forgotten-orphan TREE, measured as the AGGREGATE over the root and
    /// every member. This is the floor that makes death-by-a-thousand-cuts
    /// visible: the 2026-10-23 leak was 8.6 GB spread over 792 processes
    /// of ~3 MiB each, so no single process ever crossed the per-process
    /// floor and the guard could see none of them.
    pub(crate) forgotten_tree_footprint_mb: u64,
}

/// Split a comma-separated list into a deterministic, sorted Vec.
///
/// `parse_kinds` returns a HashSet, which would make the *reported*
/// signature depend on hash order when two entries both match. Sorting
/// keeps consecutive guard reports comparable.
pub(crate) fn sorted_signatures(csv: &str) -> Vec<String> {
    let mut out: Vec<String> = crate::parse_kinds(csv).into_iter().collect();
    out.sort();
    out
}

impl Default for ReapPolicy {
    fn default() -> Self {
        ReapPolicy {
            min_idle_hours: DEFAULT_REAP_REPORT_MIN_IDLE_HOURS,
            max_cpu_seconds: DEFAULT_REAP_REPORT_MAX_CPU_SECONDS,
            signatures: sorted_signatures(DEFAULT_REAP_REPORT_SIGNATURES),
            exempt_names: Vec::new(),
            forgotten_footprint_mb: crate::default_forgotten_orphan_footprint_mb(),
            forgotten_tree_footprint_mb: crate::default_forgotten_orphan_tree_footprint_mb(),
        }
    }
}

/// One process that looks abandoned, with the evidence that got it here.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct ReapCandidate {
    pub(crate) pid: i32,
    pub(crate) comm: String,
    /// Full command line, so the operator can tell a stale audit server
    /// from the one they are actively using.
    pub(crate) args: String,
    pub(crate) idle_hours: u64,
    /// Lifetime CPU seconds. Small, by construction.
    pub(crate) cpu_seconds: u64,
    pub(crate) rss_mb: u64,
    /// The allowlist entry that matched.
    pub(crate) signature: String,
    /// `/proc/<pid>/stat` field 22 at scan time. The kill-time
    /// re-verification compares this against the live value so a recycled
    /// PID is never signalled. Skipped in JSON: it is a kill-time nonce,
    /// not report evidence (the report already carries `idle_hours`).
    #[serde(skip_serializing)]
    pub(crate) starttime: u64,
}

/// `/proc/stat`'s `btime`: seconds since the epoch at which the clock
/// started counting, which is what `starttime` in `/proc/<pid>/stat` is
/// relative to.
pub(crate) fn read_boot_time(proc_root: &Path) -> Option<u64> {
    let stat = std::fs::read_to_string(proc_root.join("stat")).ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// The subset of `/proc/<pid>/stat` this module needs. Field numbers are
/// the kernel's 1-indexed ones, so they read the same as the man page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatFields {
    /// 3: R/S/D/Z/T/...
    pub(crate) state: char,
    /// 4: parent PID; compared against init/systemd for orphanhood.
    pub(crate) ppid: i32,
    /// 7: controlling terminal; 0 means none.
    pub(crate) tty_nr: i32,
    /// 14 + 15: user + system CPU, in clock ticks, for the whole life of
    /// the process.
    pub(crate) cpu_ticks: u64,
    /// 22: start time, in clock ticks since boot.
    pub(crate) starttime: u64,
}

/// Parse the fields after the final `)` in `/proc/<pid>/stat`.
///
/// The comm field (2) may contain spaces and parentheses, so the split
/// anchors on the last `)` rather than whitespace. Offsets below are
/// 0-indexed within that tail: field 3 is index 0, so field N is N-3.
pub(crate) fn parse_stat(stat: &str) -> Option<StatFields> {
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let get = |idx: usize| -> Option<&str> { fields.get(idx).copied() };
    Some(StatFields {
        state: get(0)?.chars().next()?,
        ppid: get(1)?.parse().ok()?,
        tty_nr: get(4)?.parse().ok()?,
        cpu_ticks: get(11)?
            .parse::<u64>()
            .ok()?
            .checked_add(get(12)?.parse::<u64>().ok()?)?,
        starttime: get(19)?.parse().ok()?,
    })
}

/// Seconds a process has existed, given its `starttime` in clock ticks.
pub(crate) fn elapsed_secs(starttime: u64, ticks_per_sec: u64, boot_time: u64, now: u64) -> u64 {
    if ticks_per_sec == 0 {
        return 0;
    }
    let started = boot_time.saturating_add(starttime / ticks_per_sec);
    now.saturating_sub(started)
}

fn matches_signature(args: &str, signatures: &[String]) -> Option<String> {
    signatures
        .iter()
        .find(|needle| !needle.is_empty() && args.contains(needle.as_str()))
        .cloned()
}

pub(crate) fn rss_mb_from_status(pid_dir: &Path) -> u64 {
    let Ok(status) = std::fs::read_to_string(pid_dir.join("status")) else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

/// The swapped-out footprint of a process, in MiB, read from a `status` file.
///
/// ADDED 2026-10-23: `read_proc_swap_mb` in main.rs reads the LIVE
/// `/proc/<pid>/status` by absolute path, which cannot be pointed at a
/// fixture tree. The tree pass needs the same number measured against a
/// fixture root, so the read is split from the path choice.
pub(crate) fn swap_mb_from_status(pid_dir: &Path) -> u64 {
    let Ok(status) = std::fs::read_to_string(pid_dir.join("status")) else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmSwap:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

/// The executable a raw `/proc/<pid>/cmdline` names: the basename of
/// argv\[0\].
///
/// ADDED 2026-10-23: the exempt list used to be matched as a substring of
/// the WHOLE command line, so the token `chrome` matched
/// `--user-data-dir=/tmp/puppeteer_dev_chrome_profile-*` and every
/// Puppeteer test browser was exempt. That is the browser family that
/// leaked 8.6 GB of orphaned processes on 2026-10-23, and the guard could
/// not see a single one of them: the exemption swallowed them before any
/// other gate ran. The exempt list is a list of PROCESS NAMES (the renice
/// path has always matched the name), so the reaper now matches the name
/// too.
///
/// CHROMIUM REWRITES ITS OWN ARGV. Chromium reuses the memory after its
/// argv for its own purposes, so `/proc/<pid>/cmdline` comes back for a
/// Chrome process as ONE NUL-FREE blob rather than as NUL-separated
/// fields. A naive "split on NUL, take the first field" therefore yields
/// the WHOLE blob, and the basename of that is whatever followed the last
/// slash in the blob — not the executable's name. That silently un-exempted
/// the operator's own Chrome, which is the exact protection the exempt
/// list exists to provide. The first whitespace-delimited token of the
/// blob IS the executable path, so that is what is used.
pub(crate) fn cmdline_executable(raw_cmdline: &str) -> String {
    let first = raw_cmdline.split('\0').next().unwrap_or("").trim();
    if first.is_empty() {
        return String::new();
    }
    let first = first.split_whitespace().next().unwrap_or(first);
    Path::new(first)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The executable NAME of a process: the basename of the binary it is
/// running, read from the `/proc/<pid>/exe` symlink.
///
/// ADDED 2026-10-23: this is the authoritative answer and it is not
/// affected by Chromium rewriting its own argv. The command line is only
/// the fallback, for the processes whose `/proc/<pid>/exe` cannot be read
/// (another user's process).
pub(crate) fn proc_exe_name(pid_dir: &Path) -> Option<String> {
    let target = std::fs::read_link(pid_dir.join("exe")).ok()?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())?;
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// The executable NAME of a process, from `/proc/<pid>/exe` when it can be
/// read and from the command line otherwise.
pub(crate) fn process_executable_name(pid_dir: &Path, raw_cmdline: &str) -> String {
    proc_exe_name(pid_dir).unwrap_or_else(|| cmdline_executable(raw_cmdline))
}

/// True when the exempt list covers this executable.
///
/// The match is on the executable NAME, exactly as the renice path has
/// always done it. Audit F119 recorded the reaper's whole-command-line
/// substring as the odd one out; this closes that gap, so the two paths
/// that share `process_exempt_names` now protect the same processes.
///
/// A token also covers a name that extends it with a `-` (`wezterm` covers
/// `wezterm-gui`), because that is what an operator listing a launcher
/// means. It deliberately does NOT extend with `_`: `chrome` protects the
/// operator's own browser, but a `chrome_crashpad_handler` is a browser
/// helper, not the session, and must stay visible to the forgotten pass.
pub(crate) fn matches_exempt(exe: &str, exempt_names: &[String]) -> bool {
    exempt_names.iter().any(|exempt| {
        if exempt.is_empty() {
            return false;
        }
        exe == exempt.as_str()
            || (exe.len() > exempt.len()
                && exe.starts_with(exempt.as_str())
                && exe.as_bytes()[exempt.len()] == b'-')
    })
}

/// One process, read once per pass.
#[derive(Debug, Clone)]
pub(crate) struct ProcEntry {
    pub(crate) pid: i32,
    pub(crate) ppid: i32,
    pub(crate) state: char,
    pub(crate) tty_nr: i32,
    pub(crate) cpu_ticks: u64,
    pub(crate) starttime: u64,
    pub(crate) comm: String,
    /// The full command line, NULs replaced by spaces.
    pub(crate) args: String,
    /// The executable NAME (basename of argv\[0\]) — what the exempt list
    /// matches.
    pub(crate) exe: String,
}

/// The processes of one pass, plus the parent/child edges between them.
///
/// ADDED 2026-10-23: the forgotten-orphan pass needs to weigh a whole
/// PROCESS TREE, and a tree is a parent/child relation, not a list of
/// unrelated PIDs. Reading the tree once per pass also means the footprint
/// of every member is read exactly once, instead of once per candidate.
#[derive(Debug, Default)]
pub(crate) struct ProcTable {
    pub(crate) entries: HashMap<i32, ProcEntry>,
    /// Parent PID -> the PIDs whose parent it is.
    pub(crate) children: HashMap<i32, Vec<i32>>,
}

impl ProcTable {
    pub(crate) fn get(&self, pid: i32) -> Option<&ProcEntry> {
        self.entries.get(&pid)
    }

    /// Every descendant of `root`, with its depth below the root, in
    /// breadth-first order.
    ///
    /// The depth is what lets the tree be ended deepest-first: a parent
    /// that outlives its children can respawn them, and a root that dies
    /// first leaves its children reparented to init — which is the exact
    /// shape this pass exists to clean up.
    ///
    /// A cycle cannot happen in a parent/child forest, but a PID can be
    /// reparented mid-walk, so the visited set is kept: a reparented
    /// subtree is simply not descended into.
    pub(crate) fn descendants(&self, root: i32) -> Vec<(i32, u32)> {
        let mut out = Vec::new();
        let mut seen: HashSet<i32> = HashSet::new();
        seen.insert(root);
        let mut queue: std::collections::VecDeque<(i32, u32)> = std::collections::VecDeque::new();
        queue.push_back((root, 0));
        while let Some((pid, depth)) = queue.pop_front() {
            for child in self.children.get(&pid).into_iter().flatten() {
                if !seen.insert(*child) {
                    continue;
                }
                out.push((*child, depth + 1));
                queue.push_back((*child, depth + 1));
            }
        }
        out
    }
}

/// Read every process in `proc_root` once.
///
/// The footprint of a process is NOT read here: `status` is expensive and
/// the table covers the whole box, so weight is read only for the members
/// of a tree that has already earned the right to be weighed.
pub(crate) fn read_proc_table(proc_root: &Path) -> ProcTable {
    let mut table = ProcTable::default();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return table;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let pid_dir = entry.path();
        let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
            continue;
        };
        let Some(fields) = parse_stat(&raw) else {
            continue;
        };
        let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
            continue;
        };
        let args = cmdline_raw.replace('\0', " ").trim().to_string();
        if args.is_empty() {
            continue;
        }
        let exe = process_executable_name(&pid_dir, &cmdline_raw);
        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .map(|c| c.trim().to_string())
            .unwrap_or_default();
        table.children.entry(fields.ppid).or_default().push(pid);
        table.entries.insert(
            pid,
            ProcEntry {
                pid,
                ppid: fields.ppid,
                state: fields.state,
                tty_nr: fields.tty_nr,
                cpu_ticks: fields.cpu_ticks,
                starttime: fields.starttime,
                comm,
                args,
                exe,
            },
        );
    }
    table
}

/// Scan `proc_root` and return every process that looks abandoned.
///
/// `now` and `ticks_per_sec` are parameters rather than reads so the whole
/// classifier is testable against a fixture proc tree. Results are sorted
/// by RSS descending, then pid, so consecutive reports are comparable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_reap_candidates(
    proc_root: &Path,
    policy: &ReapPolicy,
    boot_time: u64,
    now: u64,
    ticks_per_sec: u64,
) -> Vec<ReapCandidate> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out: Vec<ReapCandidate> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // procfs mixes PIDs with non-numeric control entries (self, net,
        // sys/fs). A PID directory is numeric.
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let pid_dir = entry.path();

        // An unreadable stat is a process that exited during the scan. Skip
        // it; it is not evidence of anything.
        let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
            continue;
        };
        let Some(fields) = parse_stat(&raw) else {
            continue;
        };

        // Only sleeping processes. R is working, D is blocked on IO, Z is
        // already dead, T is stopped: none of those is "abandoned".
        if fields.state != 'S' {
            continue;
        }
        // The decisive filter: no controlling terminal means no shell, tmux
        // pane, or agent session is holding this process.
        if fields.tty_nr != 0 {
            continue;
        }
        // Kernel threads have no cmdline to match and no business here.
        let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
            continue;
        };
        let args = cmdline_raw.replace('\0', " ").trim().to_string();
        if args.is_empty() {
            continue;
        }
        if matches_exempt(
            &process_executable_name(&pid_dir, &cmdline_raw),
            &policy.exempt_names,
        ) {
            continue;
        }
        let Some(signature) = matches_signature(&args, &policy.signatures) else {
            continue;
        };
        // A supervised service is systemd's, not abandoned (2026-11-14).
        if !outside_supervised_service(proc_root, pid) {
            continue;
        }

        let cpu_seconds = fields.cpu_ticks / ticks_per_sec.max(1);
        if cpu_seconds > policy.max_cpu_seconds {
            continue;
        }
        let age_secs = elapsed_secs(fields.starttime, ticks_per_sec, boot_time, now);
        if age_secs < policy.min_idle_hours.saturating_mul(3600) {
            continue;
        }

        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .map(|c| c.trim().to_string())
            .unwrap_or_default();
        out.push(ReapCandidate {
            pid,
            comm,
            args,
            idle_hours: age_secs / 3600,
            cpu_seconds,
            rss_mb: rss_mb_from_status(&pid_dir),
            signature,
            starttime: fields.starttime,
        });
    }

    out.sort_by(|a, b| b.rss_mb.cmp(&a.rss_mb).then(a.pid.cmp(&b.pid)));
    out
}

// --- Opt-in auto-reap ------------------------------------------------------
// Everything below only runs when the operator sets
// `reap_stale_dev_servers = true`. The scan result is stale the moment it
// is collected, so `verify_candidate_for_reap` re-checks every criterion
// against the LIVE tree immediately before `terminate_process` signals
// anything. Any doubt -- an unreadable file, a changed field, a recycled
// PID -- fails closed: the candidate is recorded as unverified and no
// signal is sent.

/// Linux USER_HZ is fixed at 100 on every arch. Shared by the scan and
/// the kill-time re-verification so the two can never disagree on ticks.
pub(crate) const PROC_TICKS_PER_SEC: u64 = 100;

/// How long SIGTERM gets to work before the SIGKILL escalation: 50 polls
/// 100ms apart. A dev server that traps TERM for cleanup finishes in
/// milliseconds; five seconds is already generous.
const TERM_GRACE_POLLS: u32 = 50;

/// ADDED 2026-10-08 (audit F120): wall-clock budget for one reap pass on the
/// blocking thread. The pass is serial and a single kill can consume ~7s of
/// grace polls, so without a budget the pass duration is unbounded in the
/// candidate count (a 97-candidate pass could hold the blocking pool for
/// ~11 minutes). Past the budget, remaining candidates are deferred to the
/// next pass, which re-scans and re-verifies them — nothing is skipped
/// permanently, and the destructive certainty bar is unchanged.
const REAP_PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// How long SIGKILL gets before the kill is declared failed: 20 polls
/// 100ms apart. Only uninterruptible sleep survives SIGKILL, and no
/// amount of waiting fixes that -- the bound just keeps the pass moving.
const KILL_GRACE_POLLS: u32 = 20;
const GRACE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Re-check a scanned candidate against the live `proc_root` immediately
/// before signalling. Every check that admitted the candidate is repeated
/// -- sleeping state, no tty, allowlist signature, exemptions, CPU
/// ceiling -- plus two the scan cannot do: the live `starttime` must
/// equal the scanned one (PID-reuse guard), and reserved PIDs are refused
/// outright. Age is NOT re-checked: a process only gets older, so a pass
/// that cleared the idle floor at scan time still clears it now.
pub(crate) fn verify_candidate_for_reap(
    proc_root: &Path,
    candidate: &ReapCandidate,
    policy: &ReapPolicy,
    ticks_per_sec: u64,
) -> bool {
    // Defence in depth: reserved PIDs and the guard itself are refused
    // even if a crafted allowlist somehow matched them.
    if candidate.pid <= 1 || candidate.pid == std::process::id() as i32 {
        return false;
    }
    let pid_dir = proc_root.join(candidate.pid.to_string());
    let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
        return false;
    };
    let Some(fields) = parse_stat(&raw) else {
        return false;
    };
    // PID reuse: same number, different process. Never signal it.
    if fields.starttime != candidate.starttime {
        return false;
    }
    if fields.state != 'S' || fields.tty_nr != 0 {
        return false;
    }
    if fields.cpu_ticks / ticks_per_sec.max(1) > policy.max_cpu_seconds {
        return false;
    }
    let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
        return false;
    };
    let args = cmdline_raw.replace('\0', " ").trim().to_string();
    if args.is_empty() {
        return false;
    }
    if matches_exempt(
        &process_executable_name(&pid_dir, &cmdline_raw),
        &policy.exempt_names,
    ) {
        return false;
    }
    if !outside_supervised_service(proc_root, candidate.pid) {
        return false;
    }
    matches_signature(&args, &policy.signatures).is_some()
}

/// What happened when the guard tried to end one process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) enum TerminateOutcome {
    /// The process is gone. `escalated_to_sigkill` tells whether SIGTERM
    /// alone did it or the SIGKILL fallback was needed.
    Signalled { escalated_to_sigkill: bool },
    /// `kill(pid, 0)` reported ESRCH before any signal was sent: the
    /// process exited on its own between verification and termination.
    AlreadyGone,
    /// Deliberately not signalled: a reserved PID, the guard itself, or a
    /// process the guard has no permission to signal.
    Refused { reason: &'static str },
    /// Signalled but still alive afterwards (SIGKILL does not reach
    /// uninterruptible sleep), or the `kill` syscall itself failed.
    Failed { reason: &'static str },
}

/// One candidate the auto-reap pass considered, with what it did about
/// it. `outcome` is `None` when re-verification failed or the pass was
/// cut short: recorded, not silently dropped, but nothing was signalled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReapedProcess {
    pub(crate) pid: i32,
    pub(crate) comm: String,
    pub(crate) signature: String,
    pub(crate) verified: bool,
    pub(crate) outcome: Option<TerminateOutcome>,
    /// FIXED 2026-10-09 (audit F124): before this, a budget-deferred
    /// candidate and a candidate that no longer verified were
    /// byte-identical records (`verified: false`, `outcome: None`), so
    /// the JSON/table trail could not tell "deferred, re-scanned next
    /// pass" from "permanently dropped" — and a PID that WAS signalled
    /// in a later pass had no completed row naming it. Additive field:
    /// `verified`/`outcome` keep their meaning and existing consumers.
    pub(crate) disposition: ReapDisposition,
}

/// Why a candidate ended the pass the way it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReapDisposition {
    /// A signal was sent, or the process was already gone.
    Signalled,
    /// The pass budget was reached before this candidate was reached; it
    /// is re-scanned and re-verified on the next pass.
    Deferred,
    /// The candidate was re-verified at kill time and no longer met the
    /// gate, so nothing was signalled and nothing further is planned.
    NotVerified,
}

/// True when `pid` names a live process. EPERM means the process exists
/// but belongs to another user; only ESRCH (and its absence from the
/// tree) means gone. A zombie still answers `kill(pid, 0)` but is already
/// dead -- its parent just has not reaped it, and the port, memory, and
/// CPU are all freed -- so zombies count as gone. An unreadable stat
/// falls back to the kill probe: a live process keeps polling rather
/// than being wrongly declared dead.
fn pid_is_alive(pid: i32) -> bool {
    // SAFETY: kill with sig 0 performs no action; it only reports
    // whether the process exists and is signallable.
    let rc = unsafe { libc::kill(pid, 0) };
    let exists = if rc == 0 {
        true
    } else {
        // SAFETY: reading errno immediately after the failed call, same thread.
        unsafe { *libc::__errno_location() != libc::ESRCH }
    };
    if !exists {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(raw) => !matches!(parse_stat(&raw).map(|f| f.state), Some('Z') | Some('X')),
        Err(_) => exists,
    }
}

/// SIGTERM `pid`, escalating to SIGKILL after the grace period. Blocking:
/// the caller runs the whole auto-reap pass on a blocking thread, never
/// on a tokio worker.
pub(crate) fn terminate_process(pid: i32) -> TerminateOutcome {
    if pid <= 1 {
        return TerminateOutcome::Refused {
            reason: "reserved pid",
        };
    }
    if pid == std::process::id() as i32 {
        return TerminateOutcome::Refused {
            reason: "guard will not signal itself",
        };
    }
    if !pid_is_alive(pid) {
        return TerminateOutcome::AlreadyGone;
    }
    // SAFETY: pid is a positive, non-self PID that existed a moment ago.
    // The residual exit-and-reuse race (microseconds between the ESRCH
    // probe and this call) is inherent to kill-by-PID and is why the
    // caller re-verified starttime immediately before; the window cannot
    // be closed further from userspace.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc != 0 {
        // SAFETY: errno read immediately after the failed call.
        let errno = unsafe { *libc::__errno_location() };
        if errno == libc::ESRCH {
            return TerminateOutcome::AlreadyGone;
        }
        if errno == libc::EPERM {
            return TerminateOutcome::Refused {
                reason: "permission denied",
            };
        }
        return TerminateOutcome::Failed {
            reason: "SIGTERM syscall failed",
        };
    }
    for _ in 0..TERM_GRACE_POLLS {
        if !pid_is_alive(pid) {
            return TerminateOutcome::Signalled {
                escalated_to_sigkill: false,
            };
        }
        std::thread::sleep(GRACE_POLL_INTERVAL);
    }
    // SAFETY: same PID as above; SIGKILL cannot be caught or ignored.
    let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
    if rc != 0 {
        // SAFETY: errno read immediately after the failed call.
        let errno = unsafe { *libc::__errno_location() };
        if errno == libc::ESRCH {
            return TerminateOutcome::Signalled {
                escalated_to_sigkill: false,
            };
        }
        return TerminateOutcome::Failed {
            reason: "SIGKILL syscall failed",
        };
    }
    for _ in 0..KILL_GRACE_POLLS {
        if !pid_is_alive(pid) {
            return TerminateOutcome::Signalled {
                escalated_to_sigkill: true,
            };
        }
        std::thread::sleep(GRACE_POLL_INTERVAL);
    }
    TerminateOutcome::Failed {
        reason: "process survived SIGKILL (uninterruptible sleep?)",
    }
}

/// Run the opt-in auto-reap pass over already-scanned `candidates`:
/// re-verify each one against the live `proc_root`, terminate what still
/// verifies, and record everything -- kills AND skips. Every action is
/// also echoed to stderr so the journal shows it without opening JSON.
/// Blocking (see `terminate_process`): the caller must run this on a
/// blocking thread.
pub(crate) fn auto_reap_stale_servers(
    proc_root: &Path,
    policy: &ReapPolicy,
    candidates: &[ReapCandidate],
    ticks_per_sec: u64,
) -> Vec<ReapedProcess> {
    reap_verified_candidates(
        proc_root,
        policy,
        candidates,
        ticks_per_sec,
        verify_candidate_for_reap,
        "reap",
        REAP_PASS_BUDGET,
    )
}

/// Re-verify pressure orphans at kill time: same liveness discipline as
/// the age-gated path (same PID incarnation, still allowlisted, still
/// detached) but WITHOUT its state/CPU/age gates — a hot young orphan
/// is the exact shape this exists for. The orphanhood proof (parent
/// still init/systemd) replaces the idle proof.
pub(crate) fn verify_orphan_for_reap(
    proc_root: &Path,
    candidate: &ReapCandidate,
    policy: &ReapPolicy,
    ticks_per_sec: u64,
) -> bool {
    let _ = ticks_per_sec;
    if candidate.pid <= 1 || candidate.pid == std::process::id() as i32 {
        return false;
    }
    let pid_dir = proc_root.join(candidate.pid.to_string());
    let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
        return false;
    };
    let Some(fields) = parse_stat(&raw) else {
        return false;
    };
    if fields.starttime != candidate.starttime {
        return false;
    }
    // Owner must STILL be dead: a PID reused under a live parent, or a
    // process reparented by anything but init, is not our kill. A
    // supervised service is never an orphan, and a process whose launching
    // session is still alive is somebody's work (2026-11-14).
    if !owner_provably_dead(proc_root, candidate.pid, fields.ppid) {
        return false;
    }
    if session_still_anchored(proc_root, candidate.pid) {
        return false;
    }
    if fields.tty_nr != 0 {
        return false;
    }
    let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
        return false;
    };
    let args = cmdline_raw.replace('\0', " ").trim().to_string();
    if args.is_empty() {
        return false;
    }
    if matches_exempt(
        &process_executable_name(&pid_dir, &cmdline_raw),
        &policy.exempt_names,
    ) {
        return false;
    }
    matches_signature(&args, &policy.signatures).is_some()
}

/// The pressure-gated orphan pass: same kill-and-record discipline as
/// auto-reap, with orphan verification instead of idle verification.
pub(crate) fn reap_pressure_orphans(
    proc_root: &Path,
    policy: &ReapPolicy,
    candidates: &[ReapCandidate],
    ticks_per_sec: u64,
) -> Vec<ReapedProcess> {
    reap_verified_candidates(
        proc_root,
        policy,
        candidates,
        ticks_per_sec,
        verify_orphan_for_reap,
        "pressure-reap",
        REAP_PASS_BUDGET,
    )
}

/// Re-verify a FORGOTTEN tree, live, immediately before the signal.
///
/// ADDED 2026-10-23: every gate is checked AGAIN at kill time, exactly as
/// the other passes do — the owner must still be dead, the root must still
/// have no terminal, the starttime must still match (so a recycled PID is
/// never signalled), the root must still be classified as a TEST job (a
/// desktop session is vetoed at the last moment too), and the tree must
/// still be heavy.
///
/// The return value is the set of members that are still OURS to signal.
/// `None` means the tree as a whole is off limits. A member that has
/// exited, or whose PID was recycled, or that has become exempt, is left
/// out of that set rather than ending the whole tree — the rest of the
/// tree is still reclaimable.
pub(crate) fn verify_forgotten_tree_for_reap(
    proc_root: &Path,
    tree: &crate::forgotten::ForgottenTree,
    policy: &ReapPolicy,
    ticks_per_sec: u64,
) -> Option<VerifiedTree> {
    let pid_dir = proc_root.join(tree.root_pid.to_string());
    let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
        return None;
    };
    let fields = parse_stat(&raw)?;
    // PID reuse: same number, different process. Never signal it.
    if fields.starttime != tree.root_starttime {
        return None;
    }
    // Owner must STILL be dead.
    if !owner_provably_dead(proc_root, tree.root_pid, fields.ppid) {
        return None;
    }
    if fields.tty_nr != 0 || fields.state != 'S' {
        return None;
    }
    // Is anybody driving it NOW? Re-checked at kill time, because a client
    // can attach between the scan and the signal: a tree that was undriven
    // when it was weighed may be in use by the time the guard reaches for
    // it, and that tree is not ours to end.
    //
    // The lifetime-CPU proxy applies ONLY when the usage question cannot be
    // answered (no debugging port, so no client can be driving it over
    // one). When the answer IS available, it replaces the proxy: a tree
    // nobody is driving is a leak however much work it did in its life.
    let usage = crate::forgotten::tree_usage(tree);
    match usage {
        crate::forgotten::Usage::Driven => return None,
        crate::forgotten::Usage::Unknown => {
            if fields.cpu_ticks / ticks_per_sec.max(1) > policy.max_cpu_seconds {
                return None;
            }
        }
        crate::forgotten::Usage::Undriven => {}
    }
    // The age floor holds at kill time too: the tree must have been
    // running long enough that "just detached and still in use" cannot
    // explain it. The scan enforced this, and the kill follows the scan
    // within seconds, so the scanned age is the right figure to check.
    if tree.age_secs < crate::forgotten::FORGOTTEN_MIN_TREE_AGE_SECS {
        return None;
    }
    let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
        return None;
    };
    let args = cmdline_raw.replace('\0', " ").trim().to_string();
    if args.is_empty() {
        return None;
    }
    if matches_exempt(
        &process_executable_name(&pid_dir, &cmdline_raw),
        &policy.exempt_names,
    ) && !crate::forgotten::browser_decides_by_veto(&args)
    {
        return None;
    }
    // The desktop-session veto applies at kill time as well: a tree that no
    // longer looks like a test job is not ours to end.
    match crate::forgotten::classify_desktop_session(&args) {
        crate::forgotten::DesktopVerdict::Test { .. } => {}
        _ => return None,
    }

    let mut members: Vec<crate::forgotten::TreeMember> = Vec::new();
    let mut skipped = 0usize;
    for member in &tree.members {
        let member_dir = proc_root.join(member.pid.to_string());
        let Ok(raw) = std::fs::read_to_string(member_dir.join("stat")) else {
            // Already gone: there is nothing left to signal.
            skipped += 1;
            continue;
        };
        let Some(fields) = parse_stat(&raw) else {
            skipped += 1;
            continue;
        };
        if fields.starttime != member.starttime {
            // The PID was recycled: this is a stranger wearing the
            // member's number. Never signal it.
            skipped += 1;
            continue;
        }
        if fields.state == 'Z' || fields.state == 'X' {
            // Already dead; the parent just has not reaped it.
            skipped += 1;
            continue;
        }
        let Ok(cmdline_raw) = std::fs::read_to_string(member_dir.join("cmdline")) else {
            skipped += 1;
            continue;
        };
        let member_args = cmdline_raw.replace('\0', " ").trim().to_string();
        // The same rule as the root: for a browser the desktop veto is the
        // instrument, not the name exemption. A member of a tree whose
        // root was proved to be a disposable TEST job is that job's own
        // machinery — the exemption exists to protect the operator's
        // applications, and a browser helper inside a dead test's tree is
        // not one.
        if !crate::forgotten::browser_decides_by_veto(&member_args)
            && matches_exempt(
                &process_executable_name(&member_dir, &cmdline_raw),
                &policy.exempt_names,
            )
        {
            skipped += 1;
            continue;
        }
        members.push(member.clone());
    }
    if members.is_empty() {
        return None;
    }

    // The tree must still be heavy: if the weight has already gone (the
    // members exited on their own), there is nothing to reclaim.
    let (root_footprint, aggregate) =
        crate::forgotten::measure_tree_footprint(proc_root, tree.root_pid, &members);
    if aggregate < policy.forgotten_tree_footprint_mb
        && root_footprint < policy.forgotten_footprint_mb
    {
        return None;
    }

    Some(VerifiedTree { members, skipped })
}

/// The members of a tree that are still ours to signal.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedTree {
    /// Signal these, deepest-first.
    pub(crate) members: Vec<crate::forgotten::TreeMember>,
    /// How many members were left alone (gone, recycled, or exempt).
    pub(crate) skipped: usize,
}

/// What happened when the guard tried to end one tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TreeTermination {
    /// Members that were signalled and are gone.
    pub(crate) members_ended: usize,
    /// Members that survived the SIGKILL escalation.
    pub(crate) members_left: usize,
    /// Members that were already gone when the tree was signalled.
    pub(crate) already_gone: usize,
    /// Members the guard refused to signal (reserved pid, permission).
    pub(crate) refused: usize,
    /// Whether the SIGKILL escalation was needed.
    pub(crate) escalated_to_sigkill: bool,
}

/// End a whole tree: SIGTERM every member at once, then SIGKILL whatever
/// is still alive.
///
/// A tree is NOT ended one process at a time. The single-process path
/// waits up to ~7s for each kill before moving on, so a 792-process tree
/// would hold the blocking thread for over an hour. Signalling every
/// member in one round and then waiting once costs about as much as a
/// single kill.
///
/// The members are ended DEEPEST FIRST: a parent that outlives its
/// children can respawn them, and a root that dies first leaves its
/// children reparented to init — which is the exact shape this pass
/// exists to clean up.
pub(crate) fn terminate_tree(members: &[crate::forgotten::TreeMember]) -> TreeTermination {
    let mut signalled: Vec<i32> = Vec::new();
    let mut already_gone = 0usize;
    let mut refused = 0usize;
    for member in members {
        let pid = member.pid;
        if pid <= 1 || pid == std::process::id() as i32 {
            refused += 1;
            continue;
        }
        if !pid_is_alive(pid) {
            already_gone += 1;
            continue;
        }
        // SAFETY: pid is a positive, non-self PID that was verified live
        // against the live proc tree immediately before this call.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc == 0 {
            signalled.push(pid);
            continue;
        }
        // SAFETY: errno read immediately after the failed call.
        let errno = unsafe { *libc::__errno_location() };
        if errno == libc::ESRCH {
            already_gone += 1;
        } else {
            refused += 1;
        }
    }

    let mut pending = signalled.clone();
    for _ in 0..TERM_GRACE_POLLS {
        if pending.is_empty() {
            break;
        }
        pending.retain(|pid| pid_is_alive(*pid));
        if pending.is_empty() {
            break;
        }
        std::thread::sleep(GRACE_POLL_INTERVAL);
    }

    let mut escalated = false;
    for pid in &pending {
        // SAFETY: same PIDs as above; SIGKILL cannot be caught or ignored.
        let rc = unsafe { libc::kill(*pid, libc::SIGKILL) };
        if rc == 0 {
            escalated = true;
        }
    }
    let mut survivors = pending.clone();
    for _ in 0..KILL_GRACE_POLLS {
        if survivors.is_empty() {
            break;
        }
        survivors.retain(|pid| pid_is_alive(*pid));
        if survivors.is_empty() {
            break;
        }
        std::thread::sleep(GRACE_POLL_INTERVAL);
    }

    TreeTermination {
        members_ended: signalled.len() - survivors.len(),
        members_left: survivors.len(),
        already_gone,
        refused,
        escalated_to_sigkill: escalated,
    }
}

/// One tree the forgotten-orphan pass considered, with what it did about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReapedTree {
    pub(crate) root_pid: i32,
    pub(crate) root_comm: String,
    /// How many processes the tree held at scan time.
    pub(crate) member_count: usize,
    /// The tree's aggregate resident-plus-swapped footprint at scan time.
    pub(crate) aggregate_footprint_mb: u64,
    pub(crate) verified: bool,
    pub(crate) members_ended: usize,
    pub(crate) members_left: usize,
    pub(crate) members_skipped: usize,
    pub(crate) escalated_to_sigkill: bool,
    pub(crate) disposition: ReapDisposition,
    /// ADDED 2026-10-24: the `--user-data-dir` the tree's root named, when
    /// the tree was ENDED and every member of it is gone.
    ///
    /// A leaked browser leaves two halves: the processes and the profile
    /// directory they owned. The guard has just proved the browser is dead
    /// and abandoned, which is a stronger proof of "nobody is using this
    /// profile" than the tmp age floor can give — so the profile can be
    /// reclaimed NOW instead of in six hours.
    ///
    /// `None` when the tree named no profile, when it was not ended, or
    /// when any member survived (`members_left > 0`): a tree that partly
    /// survived is not proof that its profile is abandoned.
    pub(crate) profile_dir: Option<std::path::PathBuf>,
}

/// End the forgotten orphan trees, under pressure only.
pub(crate) fn reap_forgotten_orphan_trees(
    proc_root: &Path,
    policy: &ReapPolicy,
    trees: &[crate::forgotten::ForgottenTree],
    ticks_per_sec: u64,
) -> Vec<ReapedTree> {
    let mut out = Vec::with_capacity(trees.len());
    let pass_started = std::time::Instant::now();
    for tree in trees {
        if pass_started.elapsed() >= REAP_PASS_BUDGET {
            eprintln!(
                "🛡️ forgotten-reap: tree {} deferred -- pass budget reached, next pass re-scans it",
                tree.root_pid,
            );
            out.push(ReapedTree {
                root_pid: tree.root_pid,
                root_comm: tree.root_comm.clone(),
                member_count: tree.member_count,
                aggregate_footprint_mb: tree.aggregate_footprint_mb,
                verified: false,
                members_ended: 0,
                members_left: 0,
                members_skipped: 0,
                escalated_to_sigkill: false,
                disposition: ReapDisposition::Deferred,
                profile_dir: None,
            });
            continue;
        }
        let Some(verified) = verify_forgotten_tree_for_reap(proc_root, tree, policy, ticks_per_sec)
        else {
            eprintln!(
                "🛡️ forgotten-reap: tree {} no longer verifies -- skipped, nothing signalled",
                tree.root_pid,
            );
            out.push(ReapedTree {
                root_pid: tree.root_pid,
                root_comm: tree.root_comm.clone(),
                member_count: tree.member_count,
                aggregate_footprint_mb: tree.aggregate_footprint_mb,
                verified: false,
                members_ended: 0,
                members_left: 0,
                members_skipped: 0,
                escalated_to_sigkill: false,
                disposition: ReapDisposition::NotVerified,
                profile_dir: None,
            });
            continue;
        };
        // Deepest first, so a parent cannot outlive its children.
        let mut members = verified.members;
        members.sort_by_key(|member| std::cmp::Reverse(member.depth));
        let outcome = terminate_tree(&members);
        eprintln!(
            "🛡️ forgotten-reap: tree {} ({} processes, {}MiB) -> {} ended, {} left, {} skipped{}",
            tree.root_pid,
            tree.member_count,
            tree.aggregate_footprint_mb,
            outcome.members_ended,
            outcome.members_left,
            verified.skipped,
            if outcome.escalated_to_sigkill {
                " (escalated to SIGKILL)"
            } else {
                ""
            },
        );
        out.push(ReapedTree {
            root_pid: tree.root_pid,
            root_comm: tree.root_comm.clone(),
            member_count: tree.member_count,
            aggregate_footprint_mb: tree.aggregate_footprint_mb,
            verified: true,
            members_ended: outcome.members_ended,
            members_left: outcome.members_left,
            members_skipped: verified.skipped,
            escalated_to_sigkill: outcome.escalated_to_sigkill,
            disposition: ReapDisposition::Signalled,
            // The profile is reclaimable ONLY when the tree is provably gone:
            // a member that survived means the browser may still be running.
            profile_dir: crate::forgotten::tree_yields_profile(tree, outcome.members_left),
        });
    }
    out
}

pub(crate) fn reap_verified_candidates(
    proc_root: &Path,
    policy: &ReapPolicy,
    candidates: &[ReapCandidate],
    ticks_per_sec: u64,
    verify: fn(&Path, &ReapCandidate, &ReapPolicy, u64) -> bool,
    log_tag: &str,
    budget: std::time::Duration,
) -> Vec<ReapedProcess> {
    let mut out = Vec::with_capacity(candidates.len());
    // ADDED 2026-10-08 (audit F120): the pass runs SERIALLY on a blocking
    // thread and each kill can sleep up to ~7s in grace polls, so an
    // unbounded pass over the 97-process population the design doc
    // describes could hold the blocking pool ~11 minutes and starve every
    // other blocking task (relocation, stash, process collection).
    // Cap the pass: candidates past the budget are left for the next
    // pass, which re-scans and re-verifies them anyway. The ~7s worst
    // case of the one terminate in flight is the only permitted overshoot.
    // `budget` is a parameter (not the const directly) so the deferral
    // path is testable in milliseconds instead of a real minute.
    let pass_started = std::time::Instant::now();
    let mut deferred = 0usize;
    for candidate in candidates {
        if pass_started.elapsed() >= budget {
            // Recorded, not silently dropped: the operator's `guard once`
            // table shows these as skipped entries, and the eprintln says
            // why. They were NOT acted on and NOT re-verified.
            eprintln!(
                "🛡️ {log_tag}: pid {} ({}) deferred -- pass budget reached, next pass re-scans it",
                candidate.pid, candidate.comm,
            );
            out.push(ReapedProcess {
                pid: candidate.pid,
                comm: candidate.comm.clone(),
                signature: candidate.signature.clone(),
                verified: false,
                outcome: None,
                disposition: ReapDisposition::Deferred,
            });
            deferred += 1;
            continue;
        }
        let verified = verify(proc_root, candidate, policy, ticks_per_sec);
        if !verified {
            eprintln!(
                "🛡️ {log_tag}: pid {} ({}) no longer verifies -- skipped, nothing signalled",
                candidate.pid, candidate.comm,
            );
            out.push(ReapedProcess {
                pid: candidate.pid,
                comm: candidate.comm.clone(),
                signature: candidate.signature.clone(),
                verified: false,
                outcome: None,
                disposition: ReapDisposition::NotVerified,
            });
            continue;
        }
        let outcome = terminate_process(candidate.pid);
        eprintln!(
            "🛡️ {log_tag}: pid {} ({}, {}) -> {outcome:?}",
            candidate.pid, candidate.comm, candidate.signature,
        );
        out.push(ReapedProcess {
            pid: candidate.pid,
            comm: candidate.comm.clone(),
            signature: candidate.signature.clone(),
            verified: true,
            outcome: Some(outcome),
            disposition: ReapDisposition::Signalled,
        });
    }
    if deferred > 0 {
        eprintln!(
            "🛡️ {log_tag}: pass budget ({:?}) reached — {} candidate(s) deferred to the next pass (re-scanned and re-verified there)",
            REAP_PASS_BUDGET, deferred
        );
    }
    out
}

// --- Pressure-gated orphan scan --------------------------------------------
// The 24h auto-reap floor cannot catch a runaway whose owner just died:
// on 2026-10-04 an 8G orphaned `bun test`, 10 min old and reparented to
// systemd --user, thrashed the box while every age-gated scan refused it.
// Under memory pressure (warn/critical) the guard may kill orphans with
// NO age, CPU, or state gates — but only when ALL of these hold:
//
// - allowlisted dev-server signature (never a generic "old process"),
// - parent is init/systemd, i.e. the owner is provably dead,
// - no controlling terminal (a disowned tmux/shell job keeps its tty,
//   which is the operator's remaining handle — those are kept),
// - not in the shared exempt list,
// - not a reserved PID and not the guard itself.
//
// The caller gates on stabilized pressure AND the `reap_orphans_on_
// pressure` opt-in (default OFF); this scan only finds candidates.

/// True when `ppid`'s command name is the init system — i.e. the process
/// was reparented because its real parent died. Covers PID 1 and the
/// systemd user manager alike (both are comm `systemd`). Anything
/// unreadable fails closed: an unprovable parent is not an orphan.
pub(crate) fn parent_comm_is_systemd(proc_root: &Path, ppid: i32) -> bool {
    if ppid <= 0 {
        return false;
    }
    std::fs::read_to_string(proc_root.join(ppid.to_string()).join("comm"))
        .map(|comm| comm.trim() == "systemd")
        .unwrap_or(false)
}

/// The cgroup v2 path of `pid` (the `0::<path>` line of
/// `/proc/<pid>/cgroup`). `None` when unreadable or not cgroup v2.
pub(crate) fn process_cgroup(proc_root: &Path, pid: i32) -> Option<String> {
    let raw = std::fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()?;
    raw.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
}

/// True when a cgroup path places a process inside a systemd SERVICE unit
/// (other than the `user@<uid>.service` manager itself, which contains
/// every user process).
pub(crate) fn cgroup_is_supervised_service(path: &str) -> bool {
    path.split('/')
        .any(|component| component.ends_with(".service") && !component.starts_with("user@"))
}

/// True only when `pid`'s cgroup is readable AND is not a systemd
/// service unit. Unreadable fails closed (treated as supervised).
pub(crate) fn outside_supervised_service(proc_root: &Path, pid: i32) -> bool {
    process_cgroup(proc_root, pid).is_some_and(|path| !cgroup_is_supervised_service(&path))
}

/// The orphanhood proof every reap path shares: the parent is
/// init/systemd AND the process is not a supervised service's member.
///
/// ADDED 2026-11-14: `parent_comm_is_systemd` alone is NOT an orphan
/// proof. A systemd service's main process has systemd as its parent BY
/// DESIGN — its owner is alive and is systemd. The pressure pass killed
/// the healthy `wave11-micro1-sync.service` (`bun scripts/….mjs`, matched
/// by the `.mjs` signature) every ~30 s for days: ~3000 kills, matched
/// one-for-one by the unit's `NRestarts`. A service's cgroup is owned by
/// its unit; systemd ends its members on stop, so nothing in one is ever
/// abandoned. Unreadable cgroup fails closed: an unprovable orphan is not
/// an orphan.
pub(crate) fn owner_provably_dead(proc_root: &Path, pid: i32, ppid: i32) -> bool {
    if !parent_comm_is_systemd(proc_root, ppid) {
        return false;
    }
    outside_supervised_service(proc_root, pid)
}

/// True when the session that launched `pid` is still alive: some member
/// of `pid`'s cgroup has a live, non-init parent OUTSIDE that cgroup (a
/// tmux pane's shell under the tmux server, an agent under its launcher).
///
/// ADDED 2026-11-14 (operator: "only kill what is safe, not active
/// work"). Reparenting to systemd only proves the IMMEDIATE parent died —
/// an agent's `bash -c 'vite &'` wrapper exits at once, while the agent
/// that will poll that server is alive in the same pane. A whole scope
/// whose every root is parent-dead is what an abandoned session looks
/// like; a scope still anchored to a live process is somebody's work.
/// Unreadable cgroup fails closed (anchored = do not kill).
pub(crate) fn session_still_anchored(proc_root: &Path, pid: i32) -> bool {
    let Some(group) = process_cgroup(proc_root, pid) else {
        return true;
    };
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return true;
    };
    for entry in entries.flatten() {
        let Some(member) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        if process_cgroup(proc_root, member).as_deref() != Some(group.as_str()) {
            continue;
        }
        let Some(fields) = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|raw| parse_stat(&raw))
        else {
            continue;
        };
        if fields.ppid <= 1 || !proc_root.join(fields.ppid.to_string()).exists() {
            continue;
        }
        if parent_comm_is_systemd(proc_root, fields.ppid) {
            continue;
        }
        if process_cgroup(proc_root, fields.ppid).as_deref() != Some(group.as_str()) {
            return true;
        }
    }
    false
}

/// Find parent-dead dev-server processes. Deliberately IGNORANT of age,
/// CPU, and run state — a hot young orphan is the exact shape this
/// exists for. Results carry the same evidence fields as reap candidates
/// (age/cpu are measured, not gated) and sort the same way.
pub(crate) fn scan_pressure_orphans(
    proc_root: &Path,
    policy: &ReapPolicy,
    boot_time: u64,
    now: u64,
    ticks_per_sec: u64,
) -> Vec<ReapCandidate> {
    let self_pid = std::process::id() as i32;
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut out: Vec<ReapCandidate> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        let Ok(raw) = std::fs::read_to_string(pid_dir.join("stat")) else {
            continue;
        };
        let Some(fields) = parse_stat(&raw) else {
            continue;
        };
        // Owner must be provably dead: reparented to init/systemd, and not
        // a supervised service (whose owner IS systemd, alive).
        if !owner_provably_dead(proc_root, pid, fields.ppid) {
            continue;
        }
        // ... and detached from any terminal: a disowned shell job is
        // the operator's, not the guard's.
        if fields.tty_nr != 0 {
            continue;
        }
        let Ok(cmdline_raw) = std::fs::read_to_string(pid_dir.join("cmdline")) else {
            continue;
        };
        let args = cmdline_raw.replace('\0', " ").trim().to_string();
        if args.is_empty() {
            continue;
        }
        if matches_exempt(
            &process_executable_name(&pid_dir, &cmdline_raw),
            &policy.exempt_names,
        ) {
            continue;
        }
        let Some(signature) = matches_signature(&args, &policy.signatures) else {
            continue;
        };
        // The launching session (tmux pane, agent) is still alive: this is
        // somebody's active work, not a leftover (2026-11-14).
        if session_still_anchored(proc_root, pid) {
            continue;
        }

        // Measured, not gated: evidence for the audit trail.
        let cpu_seconds = fields.cpu_ticks / ticks_per_sec.max(1);
        let age_secs = elapsed_secs(fields.starttime, ticks_per_sec, boot_time, now);
        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .map(|c| c.trim().to_string())
            .unwrap_or_default();
        out.push(ReapCandidate {
            pid,
            comm,
            args,
            idle_hours: age_secs / 3600,
            cpu_seconds,
            rss_mb: rss_mb_from_status(&pid_dir),
            signature,
            starttime: fields.starttime,
        });
    }

    out.sort_by(|a, b| b.rss_mb.cmp(&a.rss_mb).then(a.pid.cmp(&b.pid)));
    out
}
