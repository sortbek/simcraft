use crate::types::RotationMode;
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use tempfile::TempDir;

/// Output from a simc subprocess, including all generated report files.
pub struct SimcOutput {
    pub json: Value,
    pub html_report: Option<String>,
    pub text_output: Option<String>,
}

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

// ---- Process Registry (for cancellation) ----

use once_cell::sync::Lazy;

/// Maps job_id -> child process PID. Used to kill running sims.
static RUNNING_PROCESSES: Lazy<Mutex<HashMap<String, u32>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn register_process(job_id: &str, pid: u32) {
    RUNNING_PROCESSES
        .lock()
        .unwrap()
        .insert(job_id.to_string(), pid);
}

fn unregister_process(job_id: &str) {
    RUNNING_PROCESSES.lock().unwrap().remove(job_id);
}

/// Kill the simc process for a job. Returns true if a process was found and killed.
pub fn kill_job(job_id: &str) -> bool {
    let pid = RUNNING_PROCESSES.lock().unwrap().remove(job_id);
    if let Some(pid) = pid {
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
        #[cfg(windows)]
        {
            // Use taskkill /T to kill the process tree (simc may spawn child threads)
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(0x08000000) // CREATE_NO_WINDOW
                .output();
        }
        println!("Killed simc process {} for job {}", pid, job_id);
        true
    } else {
        false
    }
}

#[cfg(windows)]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn SetProcessAffinityMask(h: *mut std::ffi::c_void, mask: usize) -> i32;
    fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn set_process_affinity(pid: u32, threads: u32) {
    const PROCESS_SET_INFORMATION: u32 = 0x0200;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;

    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION, 0, pid);
        if h.is_null() {
            return;
        }
        let mask: usize = if threads as usize >= usize::BITS as usize {
            usize::MAX
        } else {
            (1usize << threads as usize) - 1
        };
        SetProcessAffinityMask(h, mask);
        CloseHandle(h);
    }
}

#[cfg(unix)]
extern "C" {
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

const SIMC_TIMEOUT_SECS: u64 = 600;

/// Stream both newline-terminated output and carriage-return progress frames.
///
/// SimC overwrites live progress using `\r` without a following newline. A
/// line-based reader therefore withholds in-flight profileset counts until a
/// long batch ends.
async fn stream_simc_pipe<R: AsyncRead + Unpin>(
    mut stream: R,
    is_stderr: bool,
    tx: tokio::sync::mpsc::Sender<(bool, String)>,
) {
    let mut chunk = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let n = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &byte in &chunk[..n] {
            if byte == b'\r' || byte == b'\n' {
                if !pending.is_empty() {
                    let text = String::from_utf8_lossy(&pending).trim_end().to_owned();
                    pending.clear();
                    if !text.is_empty() && tx.send((is_stderr, text)).await.is_err() {
                        return;
                    }
                }
            } else {
                pending.push(byte);
            }
        }
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending).trim_end().to_string();
        if !text.is_empty() {
            let _ = tx.send((is_stderr, text)).await;
        }
    }
}

fn max_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
}

/// Resolve the thread count from the API options.
/// A value of 0 (or absent) means auto: the desktop app reserves a couple of
/// logical CPUs to stay responsive; servers use every core, since SimC runs at
/// low priority and yields to request handling. `SIMC_THREADS` caps both.
fn resolve_threads(options: &Value) -> u32 {
    let requested = options.get("threads").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let cap = std::env::var("SIMC_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n > 0);
    thread_count(requested, max_threads(), cap, cfg!(feature = "desktop"))
}

fn thread_count(requested: u32, machine: u32, cap: Option<u32>, desktop: bool) -> u32 {
    let limit = cap.map_or(machine, |c| c.min(machine)).max(1);
    match requested {
        0 if desktop => machine.saturating_sub(2).clamp(1, limit),
        0 => limit,
        n => n.min(limit),
    }
}

const OVERRIDES: &[&str] = &[
    "override.bloodlust=1",
    "override.arcane_intellect=1",
    "override.power_word_fortitude=1",
    "override.battle_shout=1",
    "override.mystic_touch=1",
    "override.chaos_brand=1",
    "override.skyfury=1",
    "override.mark_of_the_wild=1",
    "override.hunters_mark=1",
    "override.bleeding=1",
];

const EXPANSION_OPTIONS: &[&str] = &[
    "midnight.crucible_of_erratic_energies_violence=1",
    "midnight.crucible_of_erratic_energies_sustenance=1",
    "midnight.crucible_of_erratic_energies_predation=1",
];

#[derive(Debug, Clone)]
struct Stage {
    name: Cow<'static, str>,
    target_error: f64,
}

/// Coarse-to-fine candidate stages used to construct the adaptive schedule.
/// Each entry produces an intermediate stage when its target_error is strictly
/// looser than the user's requested precision. The local pipeline benchmark
/// favored this short Simmit-style ladder: it kept high-spread topgear runs
/// competitive while avoiding expensive extra passes on low-spread gem cases.
const STAGE_CANDIDATES: &[(f64, &str)] = &[(1.0, "Broad"), (0.5, "Refine")];

/// Build the staged schedule for the user's requested `target_error`.
///
/// Keeps every candidate stage looser than `user_target_error`, then appends a
/// "Final" stage at the user's exact precision. Stages run progressively tighter
/// SimC passes; intermediates prune via `STAGE_CUTOFF_MULTIPLIER * target_error`
/// of the top (and baseline) mean. E.g. 0.2/0.05/0.01 all yield Broad,Refine,Final.
fn build_stage_schedule(user_target_error: f64) -> Vec<Stage> {
    let mut schedule: Vec<Stage> = STAGE_CANDIDATES
        .iter()
        .filter(|(te, _)| *te > user_target_error)
        .map(|(te, name)| Stage {
            name: Cow::Borrowed(name),
            target_error: *te,
        })
        .collect();
    schedule.push(Stage {
        name: Cow::Borrowed("Final"),
        target_error: user_target_error,
    });
    schedule
}

/// Parse a `stage_schedule` JSON array into `(name, target_error)` pairs,
/// dropping stages at or below the user's final precision. Each item is either a
/// bare number (`1.0`) or an object (`{"name":"Broad","target_error":1.0}` /
/// `{"te":1.0}`); unnamed stages are auto-named `Stage N`. Shared by the staged
/// runner and the local stage pipeline so the item parsing lives in one place.
pub(crate) fn parse_stage_schedule_array(
    arr: &[Value],
    user_target_error: f64,
) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let Some(target_error) = item.as_f64().or_else(|| {
            item.get("target_error")
                .or_else(|| item.get("te"))
                .and_then(|v| v.as_f64())
        }) else {
            continue;
        };
        if target_error <= user_target_error {
            continue;
        }
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Stage {}", idx + 1));
        out.push((name, target_error));
    }
    out
}

/// Test/benchmark override for the staged schedule (production omits this option;
/// the calibration bench uses it to compare brackets through the same runner).
/// Accepted shapes: `"current"`/absent (normal schedule), `[1.0, 0.5]`, or
/// `[{"name":"Broad","target_error":1.0}]`. The user's final target is always
/// appended unless the override already ends at it.
fn build_stage_schedule_from_options(options: &Value, user_target_error: f64) -> Vec<Stage> {
    let Some(raw) = options.get("stage_schedule") else {
        return build_stage_schedule(user_target_error);
    };
    if raw.as_str() == Some("current") {
        return build_stage_schedule(user_target_error);
    }
    let Some(arr) = raw.as_array() else {
        return build_stage_schedule(user_target_error);
    };

    let mut schedule: Vec<Stage> = parse_stage_schedule_array(arr, user_target_error)
        .into_iter()
        .map(|(name, target_error)| Stage {
            name: Cow::Owned(name),
            target_error,
        })
        .collect();

    let append_final = schedule
        .last()
        .map(|s| (s.target_error - user_target_error).abs() > f64::EPSILON)
        .unwrap_or(true);
    if append_final {
        schedule.push(Stage {
            name: Cow::Borrowed("Final"),
            target_error: user_target_error,
        });
    }
    schedule
}

/// Whether this run sims every combo in one pass at the user's target_error.
/// Callers set `force_single_pass` when every row is an answer (Drop Finder,
/// roster loot reports) and none may keep a pruning stage's coarse number.
fn runs_single_pass(options: &Value, combo_count: usize) -> bool {
    options
        .get("force_single_pass")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || combo_count < STAGED_THRESHOLD
}

/// Below this combo count, skip staging and run a single direct sim. The 6-stage
/// schedule needs enough combos for pruning to amortize the per-stage subprocess
/// startup cost — for small jobs a single full-precision pass is faster.
const STAGED_THRESHOLD: usize = 20;

/// Profileset count per simc invocation for intermediate staged stages. Final
/// stage is not batched (HTML report and result merging assume one invocation).
/// Overridable via the `STAGED_BATCH_PROFILESETS` env var.
pub const STAGED_BATCH_PROFILESETS: usize = 500;

fn staged_batch_size() -> usize {
    std::env::var("STAGED_BATCH_PROFILESETS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or(STAGED_BATCH_PROFILESETS)
}

/// Resume state for `run_simc_staged`. Built from a `StagedCheckpoint` by
/// `resume_staged`, or `default()` for a fresh start.
#[derive(Debug, Clone, Default)]
pub struct StagedResumeState {
    pub start_stage_idx: usize,
    /// Batch index to resume the start_stage_idx stage from. `0` = start the
    /// stage fresh (all batches still need to run).
    pub start_batch_idx: usize,
    /// Profileset results accumulated from batches already completed in the
    /// stage being resumed.
    pub resumed_batch_results: Vec<Value>,
}

/// Extract profileset names ("Combo N") from a simc input string in iteration
/// order. Used to chunk an intermediate stage's input into batches.
fn list_profileset_names(simc_input: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for line in simc_input.split('\n') {
        if let Some(caps) = PROFILESET_NAME_RE.captures(line) {
            let name = caps[1].to_string();
            if seen.insert(name.clone()) {
                names.push(name);
            }
        }
    }
    names
}

/// Min survivors retained at any pruning step. Acts as a floor inside
/// `select_kept_profilesets` so a tight distribution still advances ≥ this many.
const STAGE_MIN_KEEP: usize = 5;

/// If survivors after pruning fall to or below this number, jump straight to the
/// final precision stage instead of walking the remaining intermediate stages.
const SKIP_TO_FINAL_THRESHOLD: usize = 5;

/// Iteration count simc receives for `stage`. Purely a safety ceiling —
/// `target_error` drives the actual per-profileset count and simc stops once
/// that precision is hit, so the user's budget is the right cap for every stage.
fn iterations_for_stage(_stage: &Stage, user_iters: u32) -> u32 {
    user_iters
}

/// Progress-bar range `(start_pct, end_pct)` allocated to stage `idx` of `total`.
/// `base_start` is the lower bound of the allocated range (10 for inline jobs,
/// 50 for streamed jobs that ran Triage first), and the upper bound is always 95.
/// Skipped stages produce a visible jump forward when fast-forwarding to final.
fn progress_range_for_stage(stage_idx: usize, total_stages: usize, base_start: u8) -> (u8, u8) {
    let span = 95u8 - base_start;
    let per_stage = span as f64 / total_stages as f64;
    let start = base_start + (stage_idx as f64 * per_stage) as u8;
    let end = base_start + ((stage_idx + 1) as f64 * per_stage) as u8;
    (start, end)
}

/// Multiplier on a stage's target_error for the keep threshold. At target_error
/// `te` (95% CI half-width %), two means can overlap by up to `2 * te`; anything
/// further below the top provably can't be best, so it's safe to prune.
const STAGE_CUTOFF_MULTIPLIER: f64 = 2.0;

/// Decide which profilesets survive a stage cut. Drops any whose mean falls more
/// than `STAGE_CUTOFF_MULTIPLIER * target_error` percent below BOTH the top mean
/// (can't be best) and `baseline_mean` if provided (can't be an upgrade). The
/// baseline cutoff prunes non-upgrades early when the user already has good gear.
/// `min_keep` is a floor so a flat distribution still progresses.
fn select_kept_profilesets(
    profilesets: &[Value],
    target_error: f64,
    min_keep: usize,
    baseline_mean: Option<f64>,
) -> std::collections::HashSet<String> {
    if profilesets.is_empty() {
        return std::collections::HashSet::new();
    }

    let mut sorted: Vec<&Value> = profilesets.iter().collect();
    sorted.sort_by(|a, b| {
        let a_mean = a.get("mean").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let b_mean = b.get("mean").and_then(|v| v.as_f64()).unwrap_or(0.0);
        b_mean
            .partial_cmp(&a_mean)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let top_mean = sorted[0]
        .get("mean")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let cutoff_factor = 1.0 - STAGE_CUTOFF_MULTIPLIER * target_error / 100.0;
    let top_threshold = top_mean * cutoff_factor;
    let baseline_threshold = baseline_mean.map(|m| m * cutoff_factor).unwrap_or(f64::MIN);
    let threshold = top_threshold.max(baseline_threshold);

    let mut kept: Vec<&&Value> = sorted
        .iter()
        .filter(|ps| ps.get("mean").and_then(|v| v.as_f64()).unwrap_or(0.0) >= threshold)
        .collect();

    if kept.len() < min_keep {
        let take_n = std::cmp::min(min_keep, sorted.len());
        kept = sorted.iter().take(take_n).collect();
    }

    kept.into_iter()
        .filter_map(|ps| {
            ps.get("name")
                .and_then(|n| n.as_str())
                .map(|s| s.to_string())
        })
        .collect()
}

/// Best "current DPS" we can compare against when deciding if a combo is still
/// plausibly an upgrade. Reads the base actor mean on the profileset metric, and
/// folds in any profilesets named like "Currently Equipped*" (multi-talent jobs
/// emit one per non-first talent) — taking the max so we don't prune a combo
/// that beats one baseline but not another.
fn baseline_mean_for_pruning(raw: &Value, profilesets: &[Value]) -> Option<f64> {
    let base = raw
        .get("sim")
        .and_then(crate::result_parser::base_metric_block)
        .and_then(|d| d.get("mean"))
        .and_then(|m| m.as_f64());

    let from_profilesets = profilesets
        .iter()
        .filter(|ps| {
            ps.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.starts_with("Currently Equipped"))
        })
        .filter_map(|ps| ps.get("mean").and_then(|v| v.as_f64()))
        .fold(f64::NEG_INFINITY, f64::max);

    match (base, from_profilesets.is_finite()) {
        (Some(b), true) => Some(b.max(from_profilesets)),
        (Some(b), false) => Some(b),
        (None, true) => Some(from_profilesets),
        (None, false) => None,
    }
}

/// Named-field inputs for [`build_full_simc_input`]. The several `bool` fields
/// type-check identically as positional args, so the struct forces each call
/// site to label what it's setting.
pub struct SimcInputBuild<'a> {
    pub simc_input: &'a str,
    pub options: &'a Value,
    pub fight_style: &'a str,
    pub target_error: f64,
    pub iterations: u32,
    pub desired_targets: u32,
    pub max_time: u32,
    pub calculate_scale_factors: bool,
    pub single_actor_batch: bool,
    pub is_dungeon_route: bool,
    /// `true` for normal sims; `false` only inside Triage where the detailed
    /// per-actor report bloats output for no benefit.
    pub report_details: bool,
    /// `None` = derive parallelism from combo count + target_error. `Some(b)`
    /// = force on/off (Triage forces on; tests bypass the heuristic).
    pub force_parallel_profilesets: Option<bool>,
}

impl<'a> SimcInputBuild<'a> {
    /// Standard non-Triage build: detailed report, parallelism auto-derived.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        simc_input: &'a str,
        options: &'a Value,
        fight_style: &'a str,
        target_error: f64,
        iterations: u32,
        desired_targets: u32,
        max_time: u32,
        calculate_scale_factors: bool,
        single_actor_batch: bool,
        is_dungeon_route: bool,
    ) -> Self {
        Self {
            simc_input,
            options,
            fight_style,
            target_error,
            iterations,
            desired_targets,
            max_time,
            calculate_scale_factors,
            single_actor_batch,
            is_dungeon_route,
            report_details: true,
            force_parallel_profilesets: None,
        }
    }
}

/// User-controlled simulation parameters parsed once from the options `Value` —
/// single source of truth for defaults so the entry points can't drift apart.
/// The `unwrap_or` defaults are a safety net only (every production caller
/// populates these via `SimOptions::to_json()`) chosen to match the historical
/// `build_simc_input_from_options` values.
#[derive(Debug, Clone)]
pub struct SimParams {
    pub fight_style: String,
    pub target_error: f64,
    pub iterations: u32,
    pub desired_targets: u32,
    pub max_time: u32,
    pub single_actor_batch: bool,
}

impl SimParams {
    pub fn from_options(options: &Value) -> Self {
        Self {
            fight_style: options
                .get("fight_style")
                .and_then(|v| v.as_str())
                .unwrap_or("Patchwerk")
                .to_string(),
            target_error: options
                .get("target_error")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.1),
            // Clamp to a sane range so hand-crafted requests can't ask for
            // absurd iteration counts (same spirit as `resolve_threads`).
            iterations: (options
                .get("iterations")
                .and_then(|v| v.as_u64())
                .unwrap_or(10_000) as u32)
                .clamp(100, 1_000_000),
            desired_targets: options
                .get("desired_targets")
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as u32,
            max_time: options
                .get("max_time")
                .and_then(|v| v.as_u64())
                .unwrap_or(300) as u32,
            single_actor_batch: options
                .get("single_actor_batch")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        }
    }
}

/// Whether a SimC input carries its own `fight_style=DungeonRoute` line (bare or
/// quoted). Shared by the input builders and the server's route injection.
pub fn is_dungeon_route_input(simc_input: &str) -> bool {
    simc_input.lines().any(|l| {
        let t = l.trim();
        t == "fight_style=DungeonRoute" || t == "fight_style=\"DungeonRoute\""
    })
}

/// Every actor and profileset is an Augmentation, so all are ranked on the same
/// group metric (a talent loadout can switch a profileset to another spec).
fn is_augmentation_input(simc_input: &str) -> bool {
    let mut specs = simc_input
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            t.strip_prefix("spec=")
                .or_else(|| t.split_once("+=spec=").map(|(_, v)| v))
        })
        .peekable();
    specs.peek().is_some() && specs.all(|v| v.trim() == "augmentation")
}

/// Build the full simc input from the options Value (convenience wrapper).
pub fn build_simc_input_from_options(simc_input: &str, options: &Value) -> String {
    let p = SimParams::from_options(options);
    let calculate_scale_factors =
        options.get("sim_type").and_then(|v| v.as_str()) == Some("stat_weights");
    let is_dungeon_route = is_dungeon_route_input(simc_input);

    build_full_simc_input(&SimcInputBuild::new(
        simc_input,
        options,
        &p.fight_style,
        p.target_error,
        p.iterations,
        p.desired_targets,
        p.max_time,
        calculate_scale_factors,
        p.single_actor_batch,
        is_dungeon_route,
    ))
}

/// Build the full simc input file with all options inline (matching Raidbots format).
/// Injects consumables, expansion options after the base actor, and appends a
/// `# Simulation Options` section at the end with overrides, sim config, etc.
pub fn build_full_simc_input(b: &SimcInputBuild) -> String {
    let SimcInputBuild {
        simc_input,
        options,
        fight_style,
        target_error,
        iterations,
        desired_targets,
        max_time,
        calculate_scale_factors,
        single_actor_batch,
        is_dungeon_route,
        report_details,
        force_parallel_profilesets,
    } = *b;
    let consumables = options.get("consumables").and_then(|v| v.as_object());
    let expansion_opts = options.get("expansion_options").and_then(|v| v.as_object());
    let raid_buffs = options.get("raid_buffs").and_then(|v| v.as_object());
    let rotation_mode: RotationMode = options
        .get("rotation_mode")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // Character name for the name= line, from the `class="Name"` actor line. It is
    // written unquoted, so a value with whitespace or quotes would split into extra
    // SimC tokens (an include, or another option); such a name is left out.
    let char_name: Option<String> = simc_input.lines().find_map(|l| {
        let trimmed = l.trim();
        if trimmed.starts_with('#') {
            return None;
        }
        let idx = trimmed.find("=\"")?;
        let name = trimmed[idx + 2..].strip_suffix('"')?;
        (!name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c == '"'))
            .then(|| name.to_string())
    });

    // --- Base actor options (consumables + expansion) injected before combos ---
    let mut base_actor_lines: Vec<String> = Vec::new();

    // Actor name (matches Raidbots format)
    if let Some(name) = &char_name {
        base_actor_lines.push(format!("name={}", name));
    }

    // Consumables
    base_actor_lines.push("\n# Consumables".to_string());
    if let Some(cons) = consumables {
        for (key, val) in cons {
            if let Some(v) = val.as_str() {
                if v.is_empty() {
                    continue;
                }
                if key == "weapon_rune" {
                    base_actor_lines.push(format!("temporary_enchant=main_hand:{}", v));
                } else {
                    base_actor_lines.push(format!("{}={}", key, v));
                }
            }
        }
    }

    // Expansion options
    base_actor_lines.push("\n# Expansion Options".to_string());
    // Weapon rune: if not set via consumables, clear it
    let has_weapon_rune = consumables
        .map(|c| c.contains_key("weapon_rune"))
        .unwrap_or(false);
    if !has_weapon_rune {
        base_actor_lines.push("temporary_enchant=".to_string());
    }
    for default_opt in EXPANSION_OPTIONS {
        let parts: Vec<&str> = default_opt.splitn(2, '=').collect();
        let key = parts[0];
        let enabled = expansion_opts
            .and_then(|e| e.get(key))
            .and_then(|v| v.as_u64())
            .map(|v| v != 0)
            .unwrap_or(true);
        base_actor_lines.push(format!("{}={}", key, if enabled { "1" } else { "0" }));
    }

    // Power Infusion is a Priest's external, not a sim-wide override: a pool the
    // spec's APL invokes it from (`invoke_external_buff`), on its 2 min cooldown.
    // Off unless asked for, as Raidbots does.
    let power_infusion = raid_buffs
        .and_then(|b| b.get("power_infusion"))
        .and_then(|v| v.as_u64())
        .is_some_and(|v| v != 0);
    if power_infusion {
        base_actor_lines.push("external_buffs.pool=power_infusion:120".to_string());
    }

    // Rotation Mode (Assisted Combat / One Button)
    match rotation_mode {
        RotationMode::AssistedCombat => {
            base_actor_lines.push("\n# Rotation".to_string());
            base_actor_lines.push("use_blizzard_action_list=1".to_string());
        }
        RotationMode::OneButton => {
            base_actor_lines.push("\n# Rotation".to_string());
            base_actor_lines.push("use_blizzard_action_list=1".to_string());
            base_actor_lines.push("one_button_mode=1".to_string());
        }
        RotationMode::Default => {}
    }

    // Find insertion point for base actor options
    let input_lines: Vec<&str> = simc_input.lines().collect();
    let mut insert_idx = input_lines.len();
    for (i, line) in input_lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "### Combo 2"
            || trimmed == "# Actors"
            || trimmed.starts_with("profileset.")
            || trimmed.starts_with("copy=")
        {
            insert_idx = i;
            break;
        }
    }

    let mut result = input_lines[..insert_idx].join("\n");
    result.push('\n');
    result.push_str(&base_actor_lines.join("\n"));
    result.push('\n');
    if insert_idx < input_lines.len() {
        result.push_str("\n# Actors\n");
        result.push_str(&input_lines[insert_idx..].join("\n"));
    } else {
        // Quick sim (no combos) — still add # Actors marker for consistency
        result.push_str("\n# Actors\n");
    }

    // --- Simulation Options section at the end ---
    result.push_str("\n\n# Simulation Options\n");
    result.push_str(&format!("iterations={}\n", iterations));
    result.push_str(&format!("desired_targets={}\n", desired_targets));
    if !is_dungeon_route {
        result.push_str(&format!("max_time={}\n", max_time));
    }
    result.push_str(&format!(
        "calculate_scale_factors={}\n",
        if calculate_scale_factors { "1" } else { "0" }
    ));

    // Scale factors
    result.push_str("scale_only=strength,intellect,agility,crit,mastery,vers,haste,weapon_dps,weapon_offhand_dps\n");

    // fight_style must precede the overrides — parsing it zeroes all override.*.
    // Dungeon routes carry their own fight_style in the route block, so skip it here.
    if !is_dungeon_route {
        result.push_str(&format!("fight_style={}\n", fight_style));
    }

    // User raid-buff toggles, emitted after the fight_style line so they aren't
    // zeroed — also overrides any `=0` baked into a legacy saved route block.
    for opt in OVERRIDES {
        let key = opt
            .strip_prefix("override.")
            .and_then(|s| s.split('=').next())
            .unwrap_or("");
        let enabled = raid_buffs
            .and_then(|b| b.get(key))
            .and_then(|v| v.as_u64())
            .map(|v| v != 0)
            .unwrap_or(true);
        result.push_str(&format!(
            "override.{}={}\n",
            key,
            if enabled { "1" } else { "0" }
        ));
    }

    // Sim options
    result.push_str(&format!(
        "report_details={}\n",
        if report_details { "1" } else { "0" }
    ));
    if single_actor_batch {
        result.push_str("single_actor_batch=1\n");
    }
    // A solo Aug is simmed with SimC's stand-in allies; its gear is worth what
    // the whole group does, as Raidbots ranks it. SimC drops single_actor_batch for Aug.
    let own_dps_metric = options.get("own_dps_metric").and_then(|v| v.as_bool()) == Some(true);
    if single_actor_batch && !own_dps_metric && is_augmentation_input(simc_input) {
        result.push_str("profileset_metric=raid_dps\n");
    }
    result.push_str("optimize_expressions=1\n");
    result.push_str(&format!("target_error={}\n", target_error));

    // profileset_work_threads=1 runs profilesets in parallel (one thread each)
    // instead of SimC's default sequential mode (each profileset uses all iter
    // threads). The win depends on iters/profileset, set by target_error: at
    // te=1.0 (~150 iters) pwt=1 is 2.5× faster (sync overhead dominates); at
    // te=0.05 (~14k iters) it's 12% slower (iter parallelism wins). So enable
    // only for te > 0.2 (the early Broad/Refine stages). `parallel_profilesets`
    // overrides this for A/B testing.
    let combo_count = simc_input
        .lines()
        .filter(|l| l.trim_start().starts_with("### Combo "))
        .count();
    let enable_parallel = force_parallel_profilesets.unwrap_or_else(|| {
        match options
            .get("parallel_profilesets")
            .and_then(|v| v.as_bool())
        {
            Some(b) => b,
            None => combo_count >= 4 && target_error > 0.2,
        }
    });
    if enable_parallel {
        result.push_str("profileset_work_threads=1\n");
    }

    result
}

/// Run simc as a subprocess, streaming stderr for real-time profileset progress.
/// `on_profileset_progress(current, total)` is called whenever simc reports
/// completing a profileset (e.g. "3/7").
/// `on_log(line)` is called for every line of output from either stdout or stderr.
#[allow(clippy::too_many_arguments)]
async fn run_simc_subprocess(
    simc_path: &Path,
    raw: bool,
    job_id: &str,
    simc_input: &str,
    options: &Value,
    fight_style: &str,
    target_error: f64,
    iterations: u32,
    threads: u32,
    desired_targets: u32,
    max_time: u32,
    calculate_scale_factors: bool,
    single_actor_batch: bool,
    stage_name: &str,
    generate_html: bool,
    on_profileset_progress: impl Fn(usize, usize),
    on_log: impl Fn(&str),
    cancel: Option<crate::cancel::CancelToken>,
) -> Result<SimcOutput, String> {
    let suffix = if stage_name.is_empty() {
        String::new()
    } else {
        format!("_{}", stage_name)
    };

    let tmp_dir = TempDir::with_prefix(format!("simc_{}{}_", job_id, suffix))
        .map_err(|e| format!("Failed to create temp dir: {}", e))?;

    let input_file = tmp_dir.path().join("input.simc");
    let output_file = tmp_dir.path().join("output.json");
    let html_file = tmp_dir.path().join("report.html");

    if !simc_path.exists() {
        return Err(format!("simc binary not found at: {}", simc_path.display()));
    }

    // On Windows, remove the Zone.Identifier ADS that marks files as "downloaded
    // from the internet". Without this, Windows may block programmatic execution
    // with "Access is denied" even though the file runs fine from a terminal.
    #[cfg(windows)]
    {
        let zone_id = format!("{}:Zone.Identifier", simc_path.display());
        let _ = std::fs::remove_file(&zone_id);
    }

    let is_dungeon_route = is_dungeon_route_input(simc_input);

    // Build the full input file with all options inline. Both `prebuilt` (handler
    // already ran build_simc_input_from_options; staged overrides appended per
    // stage) and `raw` (legacy req.raw=true) skip the internal build and pass the
    // input through verbatim.
    let prebuilt = options
        .get("prebuilt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let final_input = if raw || prebuilt {
        simc_input.to_string()
    } else {
        build_full_simc_input(&SimcInputBuild::new(
            simc_input,
            options,
            fight_style,
            target_error,
            iterations,
            desired_targets,
            max_time,
            calculate_scale_factors,
            single_actor_batch,
            is_dungeon_route,
        ))
    };
    // A shared sim's request was sanitized, but backend rewrites happen after
    // that, so the text SimC will actually read is checked once more.
    if options.get("untrusted").and_then(|v| v.as_bool()) == Some(true) {
        if let Some(line) = crate::simc_directives::first_unsafe_line(&final_input) {
            return Err(format!(
                "Refusing to run a blocked SimC directive from a shared sim: {line}"
            ));
        }
    }
    std::fs::write(&input_file, &final_input)
        .map_err(|e| format!("Failed to write input file: {}", e))?;

    let mut cmd = Command::new(simc_path);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        cmd.creation_flags(0x08000000 | 0x00004000);
    }
    #[cfg(unix)]
    unsafe {
        // Unix counterpart of BELOW_NORMAL_PRIORITY_CLASS: nice 19, set before exec
        // so every SimC thread inherits it and only gets otherwise idle CPU time.
        cmd.pre_exec(|| {
            setpriority(0, 0, 19);
            Ok(())
        });
    }

    // Only pass output format and threads as CLI args — everything else is in the input file
    cmd.arg(input_file.to_str().unwrap_or(""))
        .arg(format!("json2={}", output_file.display()))
        .arg(format!("threads={}", threads));
    if generate_html {
        cmd.arg(format!("html={}", html_file.display()));
    }

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    println!(
        "Running simc: {} (threads={}, desired_targets={}, max_time={}, affinity limited)",
        simc_path.display(),
        threads,
        desired_targets,
        max_time
    );

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run simc at '{}': {}", simc_path.display(), e))?;

    // Register for cancellation + limit CPU affinity
    if let Some(pid) = child.id() {
        register_process(job_id, pid);
        #[cfg(windows)]
        set_process_affinity(pid, threads);
    }

    // Post-spawn cancel gate. Closes the spawn-to-register window where a cancel
    // arriving before the PID is registered would leave kill_job nothing to find,
    // letting the fresh subprocess run to completion. This explicit kill makes it
    // deterministic.
    if let Some(tok) = cancel.as_ref() {
        if tok.is_cancelled().await {
            let _ = child.kill().await;
            unregister_process(job_id);
            return Err(CANCEL_ERR.to_string());
        }
    }

    // Multiplex stdout + stderr through a single channel for unified log streaming.
    // Each line is tagged (is_stderr, text).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, String)>(256);

    let stderr = child.stderr.take();
    let tx_err = tx.clone();
    tokio::spawn(async move {
        if let Some(stream) = stderr {
            stream_simc_pipe(stream, true, tx_err).await;
        }
    });

    let stdout = child.stdout.take();
    let tx_out = tx.clone();
    tokio::spawn(async move {
        if let Some(stream) = stdout {
            stream_simc_pipe(stream, false, tx_out).await;
        }
    });

    // Drop our copy so rx completes when both reader tasks finish.
    drop(tx);

    let mut stderr_collected: Vec<String> = Vec::new();
    let mut stdout_collected: Vec<String> = Vec::new();

    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(SIMC_TIMEOUT_SECS), rx.recv())
            .await
        {
            Ok(Some((is_stderr, line))) => {
                let mut is_progress = false;
                if is_stderr {
                    if let Some(caps) = PROGRESS_RE.captures(&line) {
                        if let (Ok(current), Ok(total)) =
                            (caps[1].parse::<usize>(), caps[2].parse::<usize>())
                        {
                            if total > 1 && current <= total {
                                is_progress = true;
                                on_profileset_progress(current, total);
                            }
                        }
                    }
                }
                if !is_progress {
                    on_log(&line);
                }
                if is_stderr {
                    stderr_collected.push(line);
                } else {
                    stdout_collected.push(line);
                }
            }
            Ok(None) => break, // both senders dropped — streams closed
            Err(_) => {
                // Timeout — no output for SIMC_TIMEOUT_SECS, kill the child
                unregister_process(job_id);
                let _ = child.kill().await;
                return Err(format!("simc timed out after {}s", SIMC_TIMEOUT_SECS));
            }
        }
    }

    // Wait for the process to exit.
    let status = child
        .wait()
        .await
        .map_err(|e| format!("Failed to wait for simc: {}", e))?;

    unregister_process(job_id);

    if !status.success() {
        let stderr_text = stderr_collected.join("\n");
        let stdout_text = stdout_collected.join("\n");
        let error_msg = if !stderr_text.trim().is_empty() {
            stderr_text
        } else if !stdout_text.trim().is_empty() {
            stdout_text
        } else {
            "simc exited with non-zero code".to_string()
        };
        return Err(format!(
            "simc failed (exit {:?}): {}",
            status.code(),
            error_msg
        ));
    }

    if !output_file.exists() {
        return Err("simc did not produce output JSON".to_string());
    }

    let json_text = std::fs::read_to_string(&output_file)
        .map_err(|e| format!("Failed to read output JSON: {}", e))?;

    let json: Value = serde_json::from_str(&json_text)
        .map_err(|e| format!("Failed to parse output JSON: {}", e))?;

    let html_report = if generate_html && html_file.exists() {
        std::fs::read_to_string(&html_file).ok()
    } else {
        None
    };

    let text_output = if !stdout_collected.is_empty() {
        Some(stdout_collected.join("\n"))
    } else {
        None
    };

    Ok(SimcOutput {
        json,
        html_report,
        text_output,
    })
}

fn get_profileset_results(raw: &Value) -> &[Value] {
    raw.get("sim")
        .and_then(|s| s.get("profilesets"))
        .and_then(|p| p.get("results"))
        .and_then(|r| r.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[])
}

// Matches a profileset declaration like `profileset."Combo 42"+=...` and
// captures the combo name. Quotes are required: the streamed-mode iterator
// always emits the form `profileset."Combo N"+=...`, and the legacy top-gear
// path uses the same quoted form.
pub(crate) static PROFILESET_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"^\s*profileset\."(Combo \d+)""#).unwrap());
static COMBO_HEADER_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^###\s+(Combo \d+)").unwrap());
/// SimC progress frame parser. Hoisted to a `Lazy` so each `run_simc_subprocess`
/// call (one per Triage batch / staged stage) reuses the compiled pattern.
static PROGRESS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(\d+)/(\d+)").unwrap());

/// Append a `# Stage override` block to a pre-built simc input so the staged
/// loop can override the user's `target_error` (and the parallel-profilesets
/// decision) without rebuilding the whole input from scratch. SimC's
/// last-wins parsing makes the appended values authoritative.
///
/// Only used when the caller provided a pre-built input (`opts.prebuilt = true`).
fn append_stage_overrides(input: &str, stage_target_error: f64, want_parallel: bool) -> String {
    let mut out = input.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("\n# Stage override\n");
    out.push_str(&format!("target_error={}\n", stage_target_error));
    out.push_str(&format!(
        "profileset_work_threads={}\n",
        if want_parallel { 1 } else { 0 }
    ));
    out
}

pub fn filter_simc_input(
    simc_input: &str,
    keep_combos: &std::collections::HashSet<String>,
) -> String {
    let mut output: Vec<&str> = Vec::new();

    for line in simc_input.split('\n') {
        if let Some(caps) = COMBO_HEADER_RE.captures(line) {
            if keep_combos.contains(&caps[1]) {
                output.push(line);
            }
            continue;
        }
        if let Some(caps) = PROFILESET_NAME_RE.captures(line) {
            if keep_combos.contains(&caps[1]) {
                output.push(line);
            }
            continue;
        }
        output.push(line);
    }

    output.join("\n")
}

/// Run simc and return parsed JSON output. Pass `cancel = Some(token)` so a
/// cancel between job spawn and subprocess startup actually stops the work —
/// without a token Quick Sim has the same orphan-spawn race the staged path
/// closes at its stage boundaries.
pub async fn run_simc(
    simc_path: &Path,
    job_id: &str,
    simc_input: &str,
    options: &Value,
    on_log: impl Fn(&str),
    cancel: Option<crate::cancel::CancelToken>,
) -> Result<SimcOutput, String> {
    let p = SimParams::from_options(options);
    let calculate_scale_factors =
        options.get("sim_type").and_then(|v| v.as_str()) == Some("stat_weights");
    let threads = resolve_threads(options);

    let raw = options
        .get("raw")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    run_simc_subprocess(
        simc_path,
        raw,
        job_id,
        simc_input,
        options,
        &p.fight_style,
        p.target_error,
        p.iterations,
        threads,
        p.desired_targets,
        p.max_time,
        calculate_scale_factors,
        p.single_actor_batch,
        "",
        true,      // generate HTML for quick sims
        |_, _| {}, // Quick sim has no profilesets to track
        on_log,
        cancel,
    )
    .await
}

/// Sentinel error returned when staged execution aborts due to user cancel.
/// Wrapped into `StagedRunError::Other(CANCEL_ERR.into())`; `set_error`'s
/// terminal-state invariant suppresses the write either way, but the
/// explicit sentinel makes intent visible in logs.
pub const CANCEL_ERR: &str = "__cancelled_by_user__";

/// Error type returned by `run_simc_staged`.
#[derive(Debug)]
pub enum StagedRunError {
    /// The user paused mid-run; status has already been set to Paused.
    Paused,
    /// Any other error (including the user-cancel sentinel `CANCEL_ERR`).
    Other(String),
}

impl std::fmt::Display for StagedRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paused => f.write_str("paused_by_user"),
            Self::Other(s) => f.write_str(s),
        }
    }
}

impl From<String> for StagedRunError {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}

impl From<&str> for StagedRunError {
    fn from(s: &str) -> Self {
        Self::Other(s.to_string())
    }
}

/// Parse the combo_id integer out of a combo_name in the canonical "Combo N" format.
/// Returns None for any name that doesn't match.
fn parse_combo_id(name: &str) -> Option<i64> {
    name.strip_prefix("Combo ")
        .and_then(|s| s.trim().parse::<i64>().ok())
}

/// Run a multi-stage simulation for Top Gear. `cancel = Some(token)` aborts
/// cleanly at stage boundaries. `base_start` is the lower bound of the progress
/// range (10 for inline jobs, 50 for streamed jobs that ran Triage first). `pool`
/// is required for Streamed jobs (checkpoint writes + pause polling); inline jobs
/// pass `None`. Resume sets `start_stage_idx`/batch state; the `simc_input` must
/// then contain only the survivor profilesets for the resumed stage.
/// Persist a Staged checkpoint and check whether a pause has been requested.
/// No-op for non-Streamed jobs or when no pool is configured.
///
/// Returns `Err(StagedRunError::Paused)` if a pause request was honored —
/// caller should propagate to abort the staged pipeline cleanly.
async fn write_staged_checkpoint_and_check_pause(
    pool: &Option<sqlx::AnyPool>,
    job_id: &str,
    simc_input_mode: crate::models::SimcInputMode,
    checkpoint: crate::profileset_generator::checkpoint::Checkpoint,
) -> Result<(), StagedRunError> {
    if simc_input_mode != crate::models::SimcInputMode::Streamed {
        return Ok(());
    }
    let Some(p) = pool else {
        return Ok(());
    };
    if let Ok(json) = checkpoint.to_json_string() {
        let _ = sqlx::query("UPDATE jobs SET checkpoint = $1 WHERE id = $2")
            .bind(&json)
            .bind(job_id)
            .execute(p)
            .await;
    }
    let pause_repo = crate::db::JobRepo::new(p.clone());
    if let Ok(true) = pause_repo.get_pause_requested(job_id).await {
        let _ = pause_repo.set_pause_requested(job_id, false).await;
        let _ = pause_repo
            .update_status(job_id, crate::models::JobStatus::Paused)
            .await;
        return Err(StagedRunError::Paused);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn run_simc_staged(
    simc_path: &Path,
    job_id: &str,
    simc_input: &str,
    options: &Value,
    combo_count: usize,
    base_start: u8,
    simc_input_mode: crate::models::SimcInputMode,
    pool: Option<sqlx::AnyPool>,
    resume_state: StagedResumeState,
    constants: crate::profileset_generator::triage::TriageConstants,
    on_progress: impl Fn(u8, &str, &str),
    on_stage_complete: impl Fn(&str),
    on_log: impl Fn(&str) + Clone,
    cancel: Option<crate::cancel::CancelToken>,
) -> Result<SimcOutput, StagedRunError> {
    let p = SimParams::from_options(options);
    let user_iterations = p.iterations;
    let threads = resolve_threads(options);
    let desired_targets = p.desired_targets;
    let max_time = p.max_time;
    let single_actor_batch = p.single_actor_batch;

    if runs_single_pass(options, combo_count) {
        if let Some(tok) = cancel.as_ref() {
            if tok.is_cancelled().await {
                return Err(StagedRunError::Other(CANCEL_ERR.to_string()));
            }
        }
        on_progress(5, "Simulating", &format!("{} combos", combo_count));
        return run_simc_subprocess(
            simc_path,
            false, // not raw
            job_id,
            simc_input,
            options,
            &p.fight_style,
            p.target_error,
            user_iterations,
            threads,
            desired_targets,
            max_time,
            false,
            single_actor_batch,
            "direct",
            false, // skip HTML for profileset sims
            |current, total| {
                // Map profileset progress to 5%–95%
                let pct = 5 + ((current as f64 / total as f64) * 90.0) as u8;
                on_progress(
                    pct,
                    "Simulating",
                    &format!("{}/{} profilesets", current, total),
                );
            },
            on_log,
            cancel.clone(),
        )
        .await
        .map_err(Into::into);
    }

    let mut current_input = simc_input.to_string();
    let mut remaining = combo_count;
    let mut result: Option<SimcOutput> = None;

    // Collect eliminated combos' results so they appear in the final output.
    // Key: combo name, Value: profileset result object from the stage where it was cut.
    let mut eliminated: HashMap<String, Value> = HashMap::new();

    // When the caller pre-built the input (handler pipeline), each per-stage
    // subprocess call needs to:
    //   - tell the subprocess to skip rebuilding (via the cloned per-call opts)
    //   - append target_error / profileset_work_threads overrides to the input
    //     itself so SimC's last-wins parsing picks them up.
    let prebuilt = options
        .get("prebuilt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let user_parallel_override = options
        .get("parallel_profilesets")
        .and_then(|v| v.as_bool());

    let user_target_error = options
        .get("target_error")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.05);
    let stages = build_stage_schedule_from_options(options, user_target_error);
    let total_stages = stages.len();
    let final_idx = total_stages - 1;
    // Clamp start_stage_idx to a valid range. If it's past the last stage the
    // while loop body never executes and we fall through to the "no result"
    // error — the caller (resume_staged) guards against this case upstream.
    let mut stage_idx = resume_state.start_stage_idx.min(total_stages);

    // Carry-through state for resuming mid-stage: the batch index to start
    // from on the current stage, and any profileset results accumulated from
    // batches that already completed before the pause. Both are consumed by
    // the first iteration of the stage loop and reset to defaults after.
    let mut next_batch_idx_on_entry = resume_state.start_batch_idx;
    let mut resumed_batch_results = resume_state.resumed_batch_results;

    let batch_size = staged_batch_size();

    while stage_idx < total_stages {
        // Cancellation gate at every stage boundary. Closes the race where a
        // cancel landed while the previous subprocess was exiting — without
        // this, a new subprocess would spawn and could complete successfully
        // before the cancel was honored.
        if let Some(tok) = cancel.as_ref() {
            if tok.is_cancelled().await {
                return Err(StagedRunError::Other(CANCEL_ERR.to_string()));
            }
        }

        let stage = &stages[stage_idx];
        let is_final = stage_idx == final_idx;
        let (range_start, range_end) =
            progress_range_for_stage(stage_idx, total_stages, base_start);
        let stage_iters = iterations_for_stage(stage, user_iterations);
        let stage_label = stage.name.to_lowercase();
        let stage_name_for_progress = stage.name.as_ref();

        on_progress(
            range_start,
            &format!("Stage {} of {}", stage_idx + 1, total_stages),
            &format!("{} combos · {} precision", remaining, stage.name),
        );

        println!(
            "Job {}: Stage {} — {} combos, target_error={}, iterations={}",
            job_id, stage.name, remaining, stage.target_error, stage_iters
        );

        // ── Final stage: single simc invocation, no batching ────────────────
        // The Final stage produces the HTML / text report and the result we
        // return to the caller; batching it would fragment the report and
        // complicate result merging. Survivors at this point are bounded by
        // SKIP_TO_FINAL_THRESHOLD or earlier pruning, so a single run is
        // tractable in practice.
        if is_final {
            let want_parallel =
                user_parallel_override.unwrap_or(remaining >= 4 && stage.target_error > 0.2);
            let final_input = if prebuilt {
                append_stage_overrides(&current_input, stage.target_error, want_parallel)
            } else {
                current_input.clone()
            };
            let stage_result = run_simc_subprocess(
                simc_path,
                false,
                job_id,
                &final_input,
                options,
                &p.fight_style,
                stage.target_error,
                stage_iters,
                threads,
                desired_targets,
                max_time,
                false,
                single_actor_batch,
                &stage_label,
                false,
                |current, total| {
                    let pct = range_start
                        + ((current as f64 / total as f64) * (range_end - range_start) as f64)
                            as u8;
                    on_progress(
                        pct,
                        &format!("Stage {} of {}", stage_idx + 1, total_stages),
                        &format!(
                            "{}/{} profilesets · {} precision",
                            current, total, stage_name_for_progress
                        ),
                    );
                },
                on_log.clone(),
                cancel.clone(),
            )
            .await
            .map_err(StagedRunError::from)?;
            let mut stage_result = stage_result;
            let final_names = profileset_result_names(&stage_result.json);
            stage_result.json["simhammer"]["final_profileset_names"] =
                Value::Array(final_names.into_iter().map(Value::String).collect());
            result = Some(stage_result);
            on_stage_complete(&format!("{} · {} combos · done", stage.name, remaining));
            break;
        }

        // ── Intermediate stage: batched ──────────────────────────────────────
        let stage_names = list_profileset_names(&current_input);
        let total_batches = stage_names.len().div_ceil(batch_size);
        let batches: Vec<&[String]> = stage_names.chunks(batch_size).collect();
        // Survivor ids for this stage don't change across batches — compute once.
        let stage_survivor_combo_ids: Vec<i64> = stage_names
            .iter()
            .filter_map(|n| parse_combo_id(n))
            .collect();

        let mut all_results: Vec<Value> = std::mem::take(&mut resumed_batch_results);
        let mut last_batch_json: Option<Value> = None;

        // On entry to the resumed stage, start at the saved batch idx. On
        // subsequent stages, start from 0.
        let batch_start = std::mem::replace(&mut next_batch_idx_on_entry, 0);
        let batch_start = batch_start.min(total_batches);

        #[allow(clippy::needless_range_loop)]
        for batch_idx in batch_start..total_batches {
            let batch_names_set: HashSet<String> = batches[batch_idx].iter().cloned().collect();
            let filtered = filter_simc_input(&current_input, &batch_names_set);
            // Intermediate stages force per-profileset parallelism on large
            // batches; carry that decision through as an explicit override on
            // the pre-built input. (When not prebuilt, run_simc_subprocess
            // re-derives the same decision via build_full_simc_input.)
            let batch_input = if prebuilt {
                let want_parallel = user_parallel_override
                    .unwrap_or(batches[batch_idx].len() >= 4 && stage.target_error > 0.2);
                append_stage_overrides(&filtered, stage.target_error, want_parallel)
            } else {
                filtered
            };

            // Per-batch progress mapping: each batch occupies an equal slice
            // of the stage's progress range. Within a batch we further sub-
            // divide via simc's own profileset counter.
            let batch_pct_start = range_start as f64
                + (batch_idx as f64 / total_batches as f64) * (range_end - range_start) as f64;
            let batch_pct_end = range_start as f64
                + ((batch_idx + 1) as f64 / total_batches as f64)
                    * (range_end - range_start) as f64;
            let cumulative_done = batch_idx * batch_size;
            let total_for_display = stage_names.len();

            let batch_start_instant = std::time::Instant::now();
            let batch_result = run_simc_subprocess(
                simc_path,
                false,
                job_id,
                &batch_input,
                options,
                &p.fight_style,
                stage.target_error,
                stage_iters,
                threads,
                desired_targets,
                max_time,
                false,
                single_actor_batch,
                &stage_label,
                false,
                |current, total| {
                    let span = batch_pct_end - batch_pct_start;
                    let pct = (batch_pct_start + (current as f64 / total as f64) * span) as u8;
                    on_progress(
                        pct,
                        &format!("Stage {} of {}", stage_idx + 1, total_stages),
                        &format!(
                            "batch {}/{} · {}/{} profilesets · {} precision",
                            batch_idx + 1,
                            total_batches,
                            cumulative_done + current,
                            total_for_display,
                            stage_name_for_progress
                        ),
                    );
                },
                on_log.clone(),
                cancel.clone(),
            )
            .await
            .map_err(StagedRunError::from)?;
            let batch_secs = batch_start_instant.elapsed().as_secs_f64();
            let batch_ps_count = batches[batch_idx].len();
            println!(
                "[{}] Stage {} batch {}/{}: {:.1}s on {} profilesets ({:.1} ms/profileset)",
                job_id,
                stage.name,
                batch_idx + 1,
                total_batches,
                batch_secs,
                batch_ps_count,
                if batch_ps_count > 0 {
                    batch_secs * 1000.0 / batch_ps_count as f64
                } else {
                    0.0
                },
            );

            let batch_profilesets = get_profileset_results(&batch_result.json);
            all_results.extend(batch_profilesets.iter().cloned());
            last_batch_json = Some(batch_result.json);

            // Mid-stage checkpoint + pause check after every batch. survivor_combo_ids
            // stays as the input to this stage (unchanged mid-stage); next_batch_idx
            // advances; batch_results holds accumulated profileset results so we can
            // skip already-completed batches on resume.
            let checkpoint = crate::profileset_generator::checkpoint::Checkpoint {
                phase: crate::profileset_generator::checkpoint::CheckpointPhase::Staged(
                    crate::profileset_generator::checkpoint::StagedCheckpoint {
                        next_stage_idx: stage_idx,
                        next_stage_name: stage.name.to_string(),
                        survivor_combo_ids: stage_survivor_combo_ids.clone(),
                        next_batch_idx: batch_idx + 1,
                        batch_results: all_results.clone(),
                    },
                ),
                constants,
            };
            write_staged_checkpoint_and_check_pause(&pool, job_id, simc_input_mode, checkpoint)
                .await?;
        }

        // ── End of stage: prune from accumulated batch results ──────────────
        if all_results.is_empty() {
            on_stage_complete(&format!("{} · no results", stage.name));
            break;
        }

        let last_json = last_batch_json
            .as_ref()
            .expect("at least one batch must have produced a json result");
        let all_results_slice: &[Value] = &all_results;
        let baseline_mean = baseline_mean_for_pruning(last_json, all_results_slice);
        let keep_combos = select_kept_profilesets(
            all_results_slice,
            stage.target_error,
            STAGE_MIN_KEEP,
            baseline_mean,
        );

        if keep_combos.len() < all_results.len() {
            for ps in &all_results {
                let name = ps.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if !name.is_empty() && !keep_combos.contains(name) {
                    eliminated.insert(name.to_string(), ps.clone());
                }
            }
            on_stage_complete(&format!(
                "{} · {} → {} combos",
                stage.name,
                all_results.len(),
                keep_combos.len()
            ));
            println!(
                "Job {}: Stage {} complete — keeping {}/{} combos",
                job_id,
                stage.name,
                keep_combos.len(),
                all_results.len()
            );
            current_input = filter_simc_input(&current_input, &keep_combos);
            remaining = keep_combos.len();
        } else {
            on_stage_complete(&format!(
                "{} · kept all {} combos",
                stage.name,
                all_results.len()
            ));
            // Don't filter — keep current_input intact, but `remaining`
            // shrinks to the survivor count (which equals all_results.len()
            // when none were pruned).
        }

        // End-of-stage checkpoint: reset batch state to 0, survivors carry to next stage.
        let next_idx = stage_idx + 1;
        let next_name = stages
            .get(next_idx)
            .map(|s| s.name.to_string())
            .unwrap_or_else(|| "Done".to_string());
        let survivor_combo_ids: Vec<i64> = keep_combos
            .iter()
            .filter_map(|n| parse_combo_id(n))
            .collect();
        let checkpoint = crate::profileset_generator::checkpoint::Checkpoint {
            phase: crate::profileset_generator::checkpoint::CheckpointPhase::Staged(
                crate::profileset_generator::checkpoint::StagedCheckpoint {
                    next_stage_idx: next_idx,
                    next_stage_name: next_name,
                    survivor_combo_ids,
                    next_batch_idx: 0,
                    batch_results: Vec::new(),
                },
            ),
            constants,
        };
        write_staged_checkpoint_and_check_pause(&pool, job_id, simc_input_mode, checkpoint).await?;

        // Skip intermediate stages once survivors are few enough — jump to final precision.
        if remaining <= SKIP_TO_FINAL_THRESHOLD {
            stage_idx = final_idx;
        } else {
            stage_idx += 1;
        }
    }

    if let Some(ref mut output) = result {
        merge_eliminated_into_final(&mut output.json, &eliminated);
    }
    result.ok_or_else(|| StagedRunError::Other("No simulation result produced".to_string()))
}

/// Splice combos that were dropped at intermediate stages back into the final
/// profileset result array, so the UI can show their last-known DPS instead of
/// dropping them silently. Skip any name that already appears (the final stage
/// re-ran some combos at higher precision; those win).
fn merge_eliminated_into_final(json: &mut Value, eliminated: &HashMap<String, Value>) {
    if eliminated.is_empty() {
        return;
    }
    let Some(results_arr) = json
        .pointer_mut("/sim/profilesets/results")
        .and_then(|v| v.as_array_mut())
    else {
        return;
    };
    let final_names: std::collections::HashSet<String> = results_arr
        .iter()
        .filter_map(|ps| {
            ps.get("name")
                .and_then(|n| n.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    for (name, ps) in eliminated {
        if !final_names.contains(name) {
            results_arr.push(ps.clone());
        }
    }
}

/// Extract every `name` under `/sim/profilesets/results` from a simc result.
pub(crate) fn profileset_result_names(json: &Value) -> Vec<String> {
    json.pointer("/sim/profilesets/results")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|ps| {
                    ps.get("name")
                        .and_then(|n| n.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Run simc on a single Triage batch's profileset input. Same gameplay options
/// as staged sims, but kept cheap via loose precision and forced profileset
/// parallelism. Returns the parsed `sim.profilesets.results` JSON array.
#[allow(clippy::too_many_arguments)]
pub async fn run_simc_triage_batch(
    base_profile: &str,
    profileset_simc_lines: &str,
    options: &Value,
    iterations: u32,
    fight_style: &str,
    target_error: f64,
    simc_bin: &std::path::Path,
    job_id: &str,
    log_buffer: std::sync::Arc<crate::log_buffer::LogBuffer>,
    on_profileset_progress: impl Fn(usize, usize),
) -> Result<Vec<Value>, String> {
    // Only the execution-context fields (desired_targets/max_time/single_actor_batch)
    // come from options here. fight_style, target_error, and iterations are
    // stage-driven and arrive as explicit fn parameters — do NOT read them from `p`.
    let p = SimParams::from_options(options);
    let threads = resolve_threads(options);
    let desired_targets = p.desired_targets;
    let max_time = p.max_time;
    let single_actor_batch = p.single_actor_batch;
    let is_dungeon_route = fight_style == "DungeonRoute";
    let batch_input = format!("# Base Actor\n{}\n{}", base_profile, profileset_simc_lines);
    let triage_input = build_full_simc_input(&SimcInputBuild {
        // Triage forces profileset parallelism: many cheap profilesets per
        // batch beat sequential per-profileset iteration parallelism.
        force_parallel_profilesets: Some(true),
        ..SimcInputBuild::new(
            &batch_input,
            options,
            fight_style,
            target_error,
            iterations,
            desired_targets,
            max_time,
            false,
            single_actor_batch,
            is_dungeon_route,
        )
    });

    let logs = log_buffer.clone();
    let log_jid = job_id.to_string();
    let output = run_simc_subprocess(
        simc_bin,
        true, // raw — input is already fully composed above
        job_id,
        &triage_input,
        options,
        fight_style,
        target_error,
        iterations,
        threads,
        desired_targets,
        max_time,
        false, // calculate_scale_factors
        single_actor_batch,
        "triage",
        false, // generate_html
        on_profileset_progress,
        move |line| logs.push_line(&log_jid, line.to_string()),
        None, // triage batches don't carry a cancel token — caller serializes batches
    )
    .await?;

    let results = output
        .json
        .get("sim")
        .and_then(|s| s.get("profilesets"))
        .and_then(|p| p.get("results"))
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();

    Ok(results)
}

#[cfg(test)]
mod name_line_tests {
    use super::*;

    fn name_line(simc_input: &str) -> Option<String> {
        build_simc_input_from_options(simc_input, &serde_json::json!({}))
            .lines()
            .find(|l| l.starts_with("name="))
            .map(str::to_string)
    }

    #[test]
    fn the_name_line_comes_from_the_actor_line() {
        assert_eq!(
            name_line("# x=\"Commented\"\nmage=\"Thrall\""),
            Some("name=Thrall".into())
        );
    }

    /// The re-run guard reads the finished input, so everything the backend writes
    /// into it for an ordinary profile has to pass.
    #[test]
    fn a_finished_input_passes_the_shared_sim_check() {
        let fixture = include_str!("../tests/fixtures/roster_simc_paste.txt");
        let options = serde_json::json!({
            "consumables": {"flask": "flask_x", "weapon_rune": "oil_x"},
            "raid_buffs": {"bloodlust": 0},
            "expansion_options": {"midnight.crucible_of_erratic_energies_violence": 0},
        });
        let input = build_full_simc_input(&SimcInputBuild::new(
            fixture,
            &options,
            "Patchwerk",
            0.1,
            1000,
            1,
            300,
            false,
            true,
            false,
        ));
        assert_eq!(crate::simc_directives::first_unsafe_line(&input), None);
    }

    #[test]
    fn power_infusion_adds_an_external_buff_pool_only_when_on() {
        let build = |raid_buffs: Value| {
            build_full_simc_input(&SimcInputBuild::new(
                "hunter=Test
spec=beast_mastery
head=,id=1
",
                &serde_json::json!({ "raid_buffs": raid_buffs }),
                "Patchwerk",
                0.1,
                1000,
                1,
                300,
                false,
                true,
                false,
            ))
        };
        let line = "external_buffs.pool=power_infusion:120";
        assert!(build(serde_json::json!({ "power_infusion": 1 })).contains(line));
        assert!(!build(serde_json::json!({ "power_infusion": 0 })).contains(line));
        assert!(
            !build(serde_json::json!({})).contains(line),
            "off unless asked for"
        );
        assert!(
            !build(serde_json::json!({ "power_infusion": 1 })).contains("override.power_infusion"),
            "it is no sim-wide override"
        );
    }

    #[test]
    fn a_solo_augmentation_is_ranked_on_group_dps() {
        let build_with = |input: &str, single_actor_batch: bool, options: Value| {
            build_full_simc_input(&SimcInputBuild::new(
                input,
                &options,
                "Patchwerk",
                0.1,
                1000,
                1,
                300,
                false,
                single_actor_batch,
                false,
            ))
        };
        let build = |input: &str, single_actor_batch: bool| {
            build_with(input, single_actor_batch, serde_json::json!({}))
        };
        let aug = "evoker=Test\nspec=augmentation\nhead=,id=1\n";
        let dev = "evoker=Test\nspec=devastation\nhead=,id=1\n";
        let mixed = "evoker=Test\nspec=augmentation\nprofileset.\"Dev\"+=spec=devastation\n";
        assert!(build(aug, true).contains("profileset_metric=raid_dps"));
        assert!(!build(dev, true).contains("raid_dps"));
        assert!(
            !build(mixed, true).contains("raid_dps"),
            "a Devastation profileset has no group to be measured on"
        );
        assert!(
            !build(aug, false).contains("raid_dps"),
            "custom raid actors are real players, not stand-ins"
        );
        assert!(
            !build_with(aug, true, serde_json::json!({ "own_dps_metric": true }))
                .contains("raid_dps"),
            "roster runs compare upgrade % across members"
        );
    }

    /// Written unquoted, a name with whitespace would split into extra SimC tokens.
    #[test]
    fn a_name_that_would_split_into_tokens_is_left_out() {
        assert_eq!(name_line(r#"evoker="Dusk C:\x\inc.simc""#), None);
        assert_eq!(name_line("evoker=\"a\" output=x \"b\""), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use tokio::io::AsyncWriteExt;

    fn ps(name: &str, mean: f64) -> Value {
        json!({ "name": name, "mean": mean })
    }

    fn keep_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn thread_count_auto_uses_all_cores_on_servers() {
        assert_eq!(thread_count(0, 4, None, false), 4);
        assert_eq!(thread_count(0, 4, None, true), 2);
        assert_eq!(thread_count(0, 2, None, true), 1);
    }

    #[test]
    fn thread_count_cap_bounds_auto_and_explicit_requests() {
        assert_eq!(thread_count(0, 8, Some(3), false), 3);
        assert_eq!(thread_count(6, 8, Some(3), false), 3);
        assert_eq!(thread_count(0, 4, Some(16), false), 4);
        assert_eq!(thread_count(2, 8, None, false), 2);
        assert_eq!(thread_count(99, 8, None, true), 8);
    }

    #[test]
    fn sim_params_from_options_defaults_and_overrides() {
        let p = SimParams::from_options(&serde_json::json!({}));
        assert_eq!(p.fight_style, "Patchwerk");
        assert!((p.target_error - 0.1).abs() < f64::EPSILON);
        assert_eq!(p.iterations, 10_000);
        assert_eq!(p.desired_targets, 1);
        assert_eq!(p.max_time, 300);
        assert!(p.single_actor_batch);

        let p2 = SimParams::from_options(&serde_json::json!({
            "fight_style": "DungeonRoute",
            "target_error": 0.05,
            "iterations": 50000,
            "desired_targets": 3,
            "max_time": 180,
            "single_actor_batch": false
        }));
        assert_eq!(p2.fight_style, "DungeonRoute");
        assert!((p2.target_error - 0.05).abs() < f64::EPSILON);
        assert_eq!(p2.iterations, 50_000);
        assert_eq!(p2.desired_targets, 3);
        assert_eq!(p2.max_time, 180);
        assert!(!p2.single_actor_batch);
    }

    #[test]
    fn sim_params_clamps_iterations() {
        let low = SimParams::from_options(&serde_json::json!({ "iterations": 1 }));
        assert_eq!(low.iterations, 100);

        let high = SimParams::from_options(&serde_json::json!({ "iterations": 5_000_000 }));
        assert_eq!(high.iterations, 1_000_000);

        let ok = SimParams::from_options(&serde_json::json!({ "iterations": 250_000 }));
        assert_eq!(ok.iterations, 250_000);
    }

    #[tokio::test]
    async fn pipe_streams_carriage_return_progress_without_waiting_for_newline() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(stream_simc_pipe(reader, true, tx));

        writer.write_all(b"Simulating 12/100\r").await.unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
            .await
            .expect("carriage-return output should be streamed immediately")
            .expect("stream should still be open");
        assert_eq!(received, (true, "Simulating 12/100".to_string()));
    }

    #[test]
    fn triage_input_keeps_scenario_options_and_visible_progress_settings() {
        let options = json!({
            "consumables": {
                "food": "feast",
                "weapon_rune": "rune"
            },
            "raid_buffs": {
                "bloodlust": 0
            },
            "expansion_options": {
                "midnight.crucible_of_erratic_energies_violence": 0
            }
        });
        let input = "mage=\"Tester\"\nprofileset.\"Combo 1\"+=head=id=1";
        let triage_input = build_full_simc_input(&SimcInputBuild {
            force_parallel_profilesets: Some(true),
            ..SimcInputBuild::new(
                input,
                &options,
                "Patchwerk",
                2.0,
                10_000,
                3,
                180,
                false,
                true,
                false,
            )
        });

        assert!(triage_input.contains("food=feast"));
        assert!(triage_input.contains("temporary_enchant=main_hand:rune"));
        assert!(triage_input.contains("override.bloodlust=0"));
        assert!(triage_input.contains("midnight.crucible_of_erratic_energies_violence=0"));
        assert!(triage_input.contains("desired_targets=3"));
        assert!(triage_input.contains("max_time=180"));
        assert!(triage_input.contains("target_error=2"));
        assert!(triage_input.contains("report_details=1"));
        assert!(triage_input.contains("profileset_work_threads=1"));
    }

    #[test]
    fn dungeon_route_emits_user_raid_buff_overrides_after_fight_style() {
        // The MDT route block sets fight_style=DungeonRoute and zeroes every raid
        // buff. The user's per-buff toggles must be emitted *after* that block so
        // they win (SimC honors the last assignment) — letting players enable raid
        // buffs in Dungeon Route mode. Before this behavior the overrides were
        // skipped entirely for dungeon routes, so the user's choices had no effect.
        let options = json!({
            "raid_buffs": { "bloodlust": 1, "arcane_intellect": 0 }
        });
        let input = "mage=\"Tester\"\n\
            fight_style=DungeonRoute\n\
            override.bloodlust=0\n\
            override.arcane_intellect=0";
        let out = build_simc_input_from_options(input, &options);

        // The user's enabled buff is emitted (it would be absent under the old
        // skip-for-dungeon behavior) and lands after the route's fight_style line.
        assert!(out.contains("override.bloodlust=1"));
        let fs_idx = out
            .find("fight_style=DungeonRoute")
            .expect("route fight_style");
        let user_lust = out
            .rfind("override.bloodlust=1")
            .expect("user bloodlust override");
        let user_ai = out
            .rfind("override.arcane_intellect=0")
            .expect("user AI override");
        assert!(
            user_lust > fs_idx,
            "user override must come after fight_style"
        );
        assert!(
            user_ai > fs_idx,
            "user override must come after fight_style"
        );
        // fight_style is not re-emitted for dungeon routes (it lives in the block).
        assert_eq!(out.matches("fight_style=").count(), 1);
    }

    #[test]
    fn filter_simc_input_keeps_only_named_combos_inline_format() {
        // Legacy top_gear path: each combo prefixed by `### Combo N`.
        let input = "# Base Actor\nhead=base\n\
            ### Combo 1\nprofileset.\"Combo 1\"+=head=a\n\
            ### Combo 2\nprofileset.\"Combo 2\"+=head=b\n\
            ### Combo 3\nprofileset.\"Combo 3\"+=head=c";
        let out = filter_simc_input(input, &keep_set(&["Combo 2"]));
        assert!(out.contains("### Combo 2"));
        assert!(out.contains("profileset.\"Combo 2\""));
        assert!(!out.contains("### Combo 1"));
        assert!(!out.contains("profileset.\"Combo 1\""));
        assert!(!out.contains("### Combo 3"));
        assert!(!out.contains("profileset.\"Combo 3\""));
        assert!(out.contains("head=base"));
    }

    #[test]
    fn filter_simc_input_keeps_only_named_combos_streamed_format() {
        // Streamed handoff path: profileset.* lines only, no `### Combo` headers.
        // Regression test for the bug where staged-pipeline pruning silently
        // no-op'd because the filter relied on headers that don't exist here.
        let input = "# Base Actor\nhead=base\n\
            profileset.\"Combo 2\"+=head=a\n\
            profileset.\"Combo 2\"+=talents=x\n\
            profileset.\"Combo 3\"+=head=b\n\
            profileset.\"Combo 4\"+=head=c";
        let out = filter_simc_input(input, &keep_set(&["Combo 3"]));
        assert!(out.contains("profileset.\"Combo 3\"+=head=b"));
        assert!(!out.contains("profileset.\"Combo 2\""));
        assert!(!out.contains("profileset.\"Combo 4\""));
        assert!(out.contains("head=base"));
    }

    #[test]
    fn filter_simc_input_empty_keep_set_drops_all_profilesets() {
        let input = "# Base Actor\nhead=base\nprofileset.\"Combo 2\"+=head=a";
        let out = filter_simc_input(input, &keep_set(&[]));
        assert!(!out.contains("profileset."));
        assert!(out.contains("head=base"));
    }

    #[test]
    fn list_profileset_names_in_iteration_order_no_duplicates() {
        // Each combo declares multiple profileset.* lines (gear + talents) —
        // list_profileset_names should emit each combo once, in first-seen
        // order, regardless of how many times each name appears.
        let input = "# Base Actor\nhead=base\n\
            profileset.\"Combo 5\"+=head=a\n\
            profileset.\"Combo 5\"+=talents=x\n\
            profileset.\"Combo 2\"+=head=b\n\
            profileset.\"Combo 5\"+=neck=c\n\
            profileset.\"Combo 9\"+=head=d\n\
            profileset.\"Combo 2\"+=talents=y";
        let names = list_profileset_names(input);
        assert_eq!(names, vec!["Combo 5", "Combo 2", "Combo 9"]);
    }

    #[test]
    fn list_profileset_names_empty_when_no_profilesets() {
        assert!(list_profileset_names("# Base Actor\nhead=base\n").is_empty());
        assert!(list_profileset_names("").is_empty());
    }

    #[test]
    fn empty_input_returns_empty() {
        let kept = select_kept_profilesets(&[], 1.0, 5, None);
        assert!(kept.is_empty());
    }

    #[test]
    fn merge_eliminated_skips_duplicate_names() {
        // Final stage re-ran Combo A at high precision. The intermediate
        // result for A must not get re-injected over the final one.
        let mut final_json = json!({
            "sim": { "profilesets": { "results": [
                {"name": "A", "mean": 1000.0, "iter": "final"}
            ]}}
        });
        let mut eliminated: HashMap<String, Value> = HashMap::new();
        eliminated.insert(
            "A".to_string(),
            json!({"name":"A","mean": 980.0,"iter":"intermediate"}),
        );
        eliminated.insert("B".to_string(), json!({"name":"B","mean": 970.0}));

        merge_eliminated_into_final(&mut final_json, &eliminated);

        let arr = final_json
            .pointer("/sim/profilesets/results")
            .and_then(|v| v.as_array())
            .unwrap();
        // A from the final stage is preserved (mean 1000), B from intermediate is appended.
        let a = arr
            .iter()
            .find(|p| p.get("name").and_then(|n| n.as_str()) == Some("A"))
            .unwrap();
        assert_eq!(a.get("iter").and_then(|v| v.as_str()), Some("final"));
        assert!(arr
            .iter()
            .any(|p| p.get("name").and_then(|n| n.as_str()) == Some("B")));
        assert_eq!(arr.len(), 2);
    }

    #[test]
    fn merge_eliminated_is_noop_when_empty() {
        let mut json = json!({"sim":{"profilesets":{"results":[{"name":"X","mean":1.0}]}}});
        merge_eliminated_into_final(&mut json, &HashMap::new());
        let arr = json
            .pointer("/sim/profilesets/results")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn merge_eliminated_tolerates_missing_results_array() {
        // Defensive: if the simc output didn't include a results array,
        // the merge must not panic.
        let mut json = json!({"sim":{"profilesets":{}}});
        let mut eliminated = HashMap::new();
        eliminated.insert("A".to_string(), json!({"name":"A","mean":1.0}));
        merge_eliminated_into_final(&mut json, &eliminated);
        assert!(json.pointer("/sim/profilesets/results").is_none());
    }

    #[test]
    fn keeps_combos_within_two_target_error_of_top() {
        // Top = 1000, te = 1.0% → threshold = 1000 * 0.98 = 980.
        // 990 kept, 980 kept (boundary), 979.99 dropped, 950 dropped.
        let pss = vec![
            ps("a", 1000.0),
            ps("b", 990.0),
            ps("c", 980.0),
            ps("d", 979.99),
            ps("e", 950.0),
        ];
        let kept = select_kept_profilesets(&pss, 1.0, 1, None);
        assert!(kept.contains("a"));
        assert!(kept.contains("b"));
        assert!(kept.contains("c"));
        assert!(!kept.contains("d"));
        assert!(!kept.contains("e"));
    }

    #[test]
    fn min_keep_floor_takes_top_n_when_too_few_pass_threshold() {
        // Top = 1000, te = 0.1% → threshold = 1000 * 0.998 = 998.
        // Only "a" passes (1000 ≥ 998), but min_keep = 3 → top 3 by mean.
        let pss = vec![
            ps("a", 1000.0),
            ps("b", 500.0),
            ps("c", 400.0),
            ps("d", 300.0),
        ];
        let kept = select_kept_profilesets(&pss, 0.1, 3, None);
        assert_eq!(kept.len(), 3);
        assert!(kept.contains("a"));
        assert!(kept.contains("b"));
        assert!(kept.contains("c"));
        assert!(!kept.contains("d"));
    }

    #[test]
    fn all_tied_within_threshold_keeps_all() {
        // All within 1% of top, te = 1.0% (threshold = 98%) → everyone passes.
        let pss = vec![ps("a", 1000.0), ps("b", 995.0), ps("c", 990.0)];
        let kept = select_kept_profilesets(&pss, 1.0, 1, None);
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn high_target_error_keeps_more_than_low_target_error() {
        // Same data, different te → larger te keeps more.
        let pss = vec![
            ps("a", 1000.0),
            ps("b", 970.0),
            ps("c", 960.0),
            ps("d", 950.0),
        ];
        let kept_loose = select_kept_profilesets(&pss, 2.0, 1, None); // threshold = 960
        let kept_tight = select_kept_profilesets(&pss, 0.5, 1, None); // threshold = 990
        assert!(kept_loose.len() > kept_tight.len());
        assert_eq!(kept_tight.len(), 1); // only "a"
    }

    #[test]
    fn min_keep_capped_at_total_combos_count() {
        // min_keep larger than the input size shouldn't panic.
        let pss = vec![ps("a", 1000.0), ps("b", 500.0)];
        let kept = select_kept_profilesets(&pss, 0.01, 999, None);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn unnamed_profilesets_filtered_out() {
        // A profileset missing the "name" field can't be tracked downstream.
        let pss = vec![ps("a", 1000.0), json!({ "mean": 990.0 })];
        let kept = select_kept_profilesets(&pss, 1.0, 1, None);
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("a"));
    }

    #[test]
    fn missing_mean_treated_as_zero_and_drops_to_bottom() {
        // A profileset without "mean" sorts to the bottom; threshold logic still works.
        let pss = vec![
            ps("a", 1000.0),
            json!({ "name": "no_mean" }),
            ps("b", 990.0),
        ];
        let kept = select_kept_profilesets(&pss, 1.0, 1, None);
        assert!(kept.contains("a"));
        assert!(kept.contains("b"));
        assert!(!kept.contains("no_mean"));
    }

    // ---- baseline cutoff ----

    #[test]
    fn baseline_cutoff_prunes_likely_non_upgrades_when_top_is_close_to_baseline() {
        // Baseline = 1000, top alt = 1005 (marginal upgrade). te = 2.0%.
        //   top threshold     = 1005 * (1 - 0.04) =  964.8
        //   baseline threshold = 1000 * (1 - 0.04) =  960.0
        //   effective        = max(964.8, 960.0)  =  964.8
        // Without baseline: "c" at 970 would survive only the top cut anyway,
        // but adding baseline makes the cut explicit even when top tracks baseline.
        let pss = vec![
            ps("a", 1005.0),
            ps("b", 980.0),
            ps("c", 970.0),
            ps("d", 950.0),
        ];
        let kept = select_kept_profilesets(&pss, 2.0, 1, Some(1000.0));
        assert!(kept.contains("a"));
        assert!(kept.contains("b"));
        assert!(kept.contains("c"));
        assert!(!kept.contains("d"));
    }

    #[test]
    fn baseline_cutoff_drops_everything_when_no_alternatives_are_upgrades() {
        // Baseline = 1000, all alts below baseline. te = 2.0% → baseline cutoff = 960.
        // Top-only cutoff (top = 900) would keep "a"+"b" (within 4% of 900 = 864).
        // Baseline cutoff (960) drops all. min_keep = 1 still tops up to 1 survivor
        // so the runner has something to keep around for the next stage / final.
        let pss = vec![ps("a", 900.0), ps("b", 880.0), ps("c", 850.0)];
        let kept = select_kept_profilesets(&pss, 2.0, 1, Some(1000.0));
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("a"));
    }

    #[test]
    fn baseline_cutoff_only_applies_when_stricter_than_top() {
        // Big upgrade exists: top = 1200, baseline = 1000, te = 2.0%.
        //   top threshold     = 1200 * 0.96 = 1152
        //   baseline threshold = 1000 * 0.96 =  960
        //   effective        = max(1152, 960) = 1152
        // Combo "b" at 1100 is above baseline cutoff (960) but below top cutoff
        // (1152) — top-cutoff dominates, "b" drops.
        let pss = vec![ps("a", 1200.0), ps("b", 1100.0), ps("c", 1050.0)];
        let kept = select_kept_profilesets(&pss, 2.0, 1, Some(1000.0));
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("a"));
    }

    #[test]
    fn baseline_none_behaves_like_top_only_cutoff() {
        // Sanity: passing None reproduces the pre-baseline behavior exactly.
        let pss = vec![ps("a", 1000.0), ps("b", 990.0), ps("c", 950.0)];
        let kept_none = select_kept_profilesets(&pss, 1.0, 1, None);
        let kept_baseline_neg_inf = select_kept_profilesets(&pss, 1.0, 1, Some(f64::MIN));
        assert_eq!(kept_none, kept_baseline_neg_inf);
    }

    // ---- baseline_mean_for_pruning ----

    fn sim_with_base_actor_dps(mean: f64) -> Value {
        json!({
            "sim": {
                "players": [{ "collected_data": { "dps": { "mean": mean } } }]
            }
        })
    }

    #[test]
    fn baseline_reads_base_actor_dps_from_sim_output() {
        let raw = sim_with_base_actor_dps(1000.0);
        assert_eq!(baseline_mean_for_pruning(&raw, &[]), Some(1000.0));
    }

    #[test]
    fn baseline_takes_max_of_base_actor_and_currently_equipped_profilesets() {
        // Multi-talent job: base actor on talent A is 950, Currently Equipped (B)
        // profileset is 1010. Use the larger.
        let raw = sim_with_base_actor_dps(950.0);
        let pss = vec![ps("Currently Equipped (B)", 1010.0), ps("Combo 2", 900.0)];
        assert_eq!(baseline_mean_for_pruning(&raw, &pss), Some(1010.0));
    }

    #[test]
    fn baseline_returns_none_when_no_player_dps_and_no_baseline_profileset() {
        let raw = json!({ "sim": { "players": [] } });
        let pss = vec![ps("Combo 2", 900.0)];
        assert_eq!(baseline_mean_for_pruning(&raw, &pss), None);
    }

    #[test]
    fn baseline_falls_back_to_currently_equipped_profileset_when_player_dps_missing() {
        let raw = json!({ "sim": { "players": [] } });
        let pss = vec![ps("Currently Equipped", 1000.0)];
        assert_eq!(baseline_mean_for_pruning(&raw, &pss), Some(1000.0));
    }

    // ---- iterations_for_stage ----

    fn stage(name: &'static str, target_error: f64) -> Stage {
        Stage {
            name: Cow::Borrowed(name),
            target_error,
        }
    }

    #[test]
    fn force_single_pass_skips_staging_at_any_combo_count() {
        use serde_json::json;
        // Drop Finder / roster loot reports: every row is an answer, so none of
        // them may end up holding a pruning stage's coarse number.
        assert!(runs_single_pass(&json!({"force_single_pass": true}), 500));
        assert!(!runs_single_pass(&json!({"force_single_pass": false}), 500));
        // Small runs stay single-pass on the combo-count threshold alone.
        assert!(runs_single_pass(&json!({}), STAGED_THRESHOLD - 1));
        assert!(!runs_single_pass(&json!({}), STAGED_THRESHOLD));
    }

    #[test]
    fn iterations_for_stage_returns_user_iters_for_every_stage() {
        // No per-stage caps any more — simc's auto-tuner driven by `target_error`
        // decides actual iteration count. The user's budget is the safety ceiling.
        assert_eq!(iterations_for_stage(&stage("Broad", 1.0), 10_000), 10_000);
        assert_eq!(iterations_for_stage(&stage("Refine", 0.5), 10_000), 10_000);
        assert_eq!(iterations_for_stage(&stage("Final", 0.05), 50_000), 50_000);
        assert_eq!(
            iterations_for_stage(&stage("Final", 0.01), 100_000),
            100_000
        );
    }

    #[test]
    fn stage_candidates_target_errors_are_strictly_tightening() {
        // Target errors must be monotonically tightening so the schedule
        // produces a coarse-to-fine sequence.
        let mut prev_te = f64::INFINITY;
        for (te, _) in STAGE_CANDIDATES {
            assert!(
                *te < prev_te,
                "target_error {} should be tighter than previous {}",
                te,
                prev_te
            );
            prev_te = *te;
        }
    }

    // ---- progress_range_for_stage ----

    #[test]
    fn progress_ranges_span_10_to_95_inline() {
        // Inline (eager) path: base_start = 10, spans 10..95.
        let (start, _) = progress_range_for_stage(0, 6, 10);
        assert_eq!(start, 10);
        let (_, end) = progress_range_for_stage(5, 6, 10);
        assert!((90..=95).contains(&end));
    }

    #[test]
    fn progress_ranges_span_50_to_95_streamed() {
        // Streamed path: base_start = 50, spans 50..95.
        let (start, _) = progress_range_for_stage(0, 6, 50);
        assert_eq!(start, 50);
        let (_, end) = progress_range_for_stage(5, 6, 50);
        assert!((90..=95).contains(&end));
    }

    #[test]
    fn progress_ranges_are_monotonic_and_non_overlapping() {
        let total = 6;
        // Test both inline (base_start=10) and streamed (base_start=50) paths.
        for base_start in [10u8, 50u8] {
            let mut prev_end = 0u8;
            for i in 0..total {
                let (start, end) = progress_range_for_stage(i, total, base_start);
                assert!(
                    start >= prev_end,
                    "base_start={base_start} stage {i} start {start} < prev end {prev_end}"
                );
                assert!(
                    end > start,
                    "base_start={base_start} stage {i} end {end} <= start {start}"
                );
                prev_end = end;
            }
        }
    }

    // ---- staged schedule sanity ----

    fn schedule_targets(user_te: f64) -> Vec<f64> {
        build_stage_schedule(user_te)
            .into_iter()
            .map(|s| s.target_error)
            .collect()
    }

    #[test]
    fn schedule_targets_decrease_monotonically_at_every_user_precision() {
        for user_te in [2.5, 1.0, 0.2, 0.1, 0.05, 0.02, 0.01, 0.005] {
            let stages = build_stage_schedule(user_te);
            let mut prev = f64::INFINITY;
            for stage in &stages {
                assert!(
                    stage.target_error <= prev,
                    "user_te={user_te}: stage {} target_error {} > previous {}",
                    stage.name,
                    stage.target_error,
                    prev
                );
                prev = stage.target_error;
            }
        }
    }

    #[test]
    fn schedule_final_stage_is_user_target_error() {
        for user_te in [2.5, 0.5, 0.2, 0.05, 0.01, 0.005] {
            let stages = build_stage_schedule(user_te);
            let last = stages.last().expect("schedule must be non-empty");
            assert_eq!(last.name, "Final");
            assert!(
                (last.target_error - user_te).abs() < f64::EPSILON,
                "user_te={user_te}: final stage target_error was {}",
                last.target_error
            );
        }
    }

    #[test]
    fn schedule_at_005_matches_benchmark_selected_schedule() {
        assert_eq!(schedule_targets(0.05), vec![1.0, 0.5, 0.05]);
    }

    #[test]
    fn schedule_drops_intermediate_stages_tighter_than_user_precision() {
        // user_te=0.2 should not run a 0.1/0.05 intermediate pass — those would
        // be more precise than the user asked for.
        assert_eq!(schedule_targets(0.2), vec![1.0, 0.5, 0.2]);
        assert_eq!(schedule_targets(0.5), vec![1.0, 0.5]);
        assert_eq!(schedule_targets(1.0), vec![1.0]);
    }

    #[test]
    fn schedule_keeps_same_intermediates_for_tighter_user_precision() {
        assert_eq!(schedule_targets(0.01), vec![1.0, 0.5, 0.01]);
    }

    #[test]
    fn schedule_handles_user_target_error_between_candidate_stops() {
        // 0.3 doesn't match a candidate — keeps stages > 0.3 and appends Final(0.3).
        assert_eq!(schedule_targets(0.3), vec![1.0, 0.5, 0.3]);
    }

    #[test]
    fn schedule_at_very_loose_user_precision_collapses_to_single_final_stage() {
        // user_te=3.0 has no looser candidates — runs a single Final pass.
        let stages = build_stage_schedule(3.0);
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].name, "Final");
        assert_eq!(stages[0].target_error, 3.0);
    }

    #[test]
    fn schedule_override_is_only_used_when_option_is_present() {
        let options = serde_json::json!({});
        let stages = build_stage_schedule_from_options(&options, 0.05);
        assert_eq!(
            stages.iter().map(|s| s.target_error).collect::<Vec<_>>(),
            vec![1.0, 0.5, 0.05]
        );
    }

    #[test]
    fn schedule_override_appends_user_final_precision() {
        let options = serde_json::json!({
            "stage_schedule": [
                {"name": "Broad", "target_error": 1.0},
                {"name": "Refine", "target_error": 0.5}
            ]
        });
        let stages = build_stage_schedule_from_options(&options, 0.05);
        assert_eq!(
            stages.iter().map(|s| s.target_error).collect::<Vec<_>>(),
            vec![1.0, 0.5, 0.05]
        );
        assert_eq!(stages.last().unwrap().name, "Final");
    }
}
