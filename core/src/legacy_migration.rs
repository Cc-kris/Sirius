//! One-shot migration of user data from the previous application
//! identity (`app.galley`) to the current one (`app.sirius`).
//!
//! Changing the Tauri `identifier` moves the user data directory from
//! `<config_dir>/app.galley` to `<config_dir>/app.sirius`. Existing users
//! (e.g. v0.6.6 installs) would otherwise see a brand-new, empty data
//! directory after upgrading. This module implements the manual
//! "从 Sirius 迁移" action in Settings → Runtime: it copies every user
//! artifact across and reports progress as a percentage so the GUI can
//! render a live progress bar.
//!
//! Design notes:
//! - **Copy, never rename** — the user asked to keep the legacy
//!   directory intact, so a second run (or a manual rollback) is cheap.
//! - **Excludes `managed-ga-state/temp/`** — scratch state, not user
//!   data; mirrors `migration_backup::BACKUP_EXCLUDED_DIRS`.
//! - **Marker file** `.adopted-from-galley` in the target dir makes the
//!   operation idempotent and proves a completed migration.
//! - **Fail loudly** — any partial copy aborts and reports the error;
//!   the caller surfaces it to the user instead of leaving a half-filled
//!   directory behind.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::Serialize;
use sqlx::migrate::{Migration as SqlxMigration, MigrationType};
use sqlx::{Connection, Sqlite};
use tauri::{AppHandle, Emitter, Runtime, State};
use tauri_plugin_sql::MigrationKind;

use crate::app_paths;
use crate::db::SqliteGalley;
use crate::db_migrations;

/// Event name for progress broadcasts. Carries a 0–100 percentage plus
/// a human-readable phase so the GUI can label the bar.
const PROGRESS_EVENT: &str = "legacy-migration-progress";

/// Marker file written into the target directory after a successful
/// copy. It records the legacy side's fingerprint at the time of the
/// run, so a later probe can tell "nothing new since" (hide the action)
/// from "the old app kept writing" (offer an additive sync).
const MIGRATION_MARKER: &str = ".adopted-from-galley";

/// Identity of the legacy data set at the moment of a run: the database
/// file's size and mtime plus the count and total size of the copied
/// files. Cheap to compute (a directory walk, no hashing of contents)
/// and precise enough to notice new conversations or new files.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceFingerprint {
    db_size: u64,
    db_mtime: u64,
    files: u64,
    bytes: u64,
}

/// Contents of [`MIGRATION_MARKER`]. `fingerprint` is `None` for markers
/// written by older builds (plain `migrated\n`), which we treat as "some
/// migration happened, but we cannot prove the legacy side is
/// unchanged" — so a sync stays available instead of locking the user
/// out of data the old app wrote afterwards.
#[derive(Debug, Clone)]
struct MigrationMarker {
    fingerprint: Option<SourceFingerprint>,
}

impl MigrationMarker {
    fn render(&self) -> String {
        match &self.fingerprint {
            Some(fp) => format!(
                "migrated\nfingerprint:{}:{}:{}:{}\n",
                fp.db_size, fp.db_mtime, fp.files, fp.bytes
            ),
            None => "migrated\n".to_string(),
        }
    }
}

fn read_marker(target: &Path) -> Option<MigrationMarker> {
    let path = target.join(MIGRATION_MARKER);
    if !path.exists() {
        return None;
    }
    let raw = fs::read_to_string(&path).unwrap_or_default();
    let fingerprint = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("fingerprint:"))
        .and_then(|rest| {
            let parts: Vec<&str> = rest.split(':').collect();
            if parts.len() != 4 {
                return None;
            }
            Some(SourceFingerprint {
                db_size: parts[0].parse().ok()?,
                db_mtime: parts[1].parse().ok()?,
                files: parts[2].parse().ok()?,
                bytes: parts[3].parse().ok()?,
            })
        });
    Some(MigrationMarker { fingerprint })
}

fn write_marker(target: &Path, fingerprint: SourceFingerprint) -> std::io::Result<()> {
    fs::write(
        target.join(MIGRATION_MARKER),
        MigrationMarker {
            fingerprint: Some(fingerprint),
        }
        .render(),
    )
}

/// What a previous run's marker says about the legacy side now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerVerdict {
    /// No marker at all: this is the first migration.
    FirstRun,
    /// Marker matches the legacy side exactly — nothing new to copy.
    AlreadySynced,
    /// Marker differs (the old app wrote more) or predates fingerprints:
    /// offer an additive sync.
    OutOfDate,
}

/// Decide what a second click on the migrate button should do. Kept as a
/// standalone function so the three outcomes are testable without a
/// filesystem, a Tauri handle, or a real legacy install.
fn classify_marker(marker: Option<&MigrationMarker>, current: &SourceFingerprint) -> MarkerVerdict {
    match marker {
        None => MarkerVerdict::FirstRun,
        Some(m) if m.fingerprint.as_ref() == Some(current) => MarkerVerdict::AlreadySynced,
        Some(_) => MarkerVerdict::OutOfDate,
    }
}

/// Measure the legacy data set. A missing directory yields all zeros,
/// which never matches a real fingerprint.
fn source_fingerprint(source: &Path) -> SourceFingerprint {
    let db = source.join(app_paths::DB_FILENAME);
    let (db_size, db_mtime) = fs::metadata(&db)
        .map(|m| (m.len(), mtime_secs(&m)))
        .unwrap_or((0, 0));

    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut stack = vec![(source.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_rel = rel.join(entry.file_name());
            if is_excluded(&entry_rel, EXCLUDED_DIRS) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push((entry.path(), entry_rel));
            } else if file_type.is_file() && !is_database_file(&entry.file_name()) {
                files += 1;
                bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }

    SourceFingerprint {
        db_size,
        db_mtime,
        files,
        bytes,
    }
}

fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Subtrees excluded from the copy, as path components relative to the
/// legacy data directory. Mirrors the backup exclusion list: `temp/`
/// is throwaway scratch state, not user data.
const EXCLUDED_DIRS: &[&[&str]] = &[&["managed-ga-state", "temp"]];

/// Sub-status reported to the GUI before a copy starts.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum LegacyMigrationProbe {
    /// Nothing to do — either no legacy directory exists, or the
    /// migration already completed on a previous run.
    ///
    /// `detected` is the location the probe actually looked at (the
    /// default legacy data directory, or the folder the user picked).
    /// The GUI prints it verbatim so "nothing found" is actionable
    /// instead of a dead end: the user can see *where* we looked.
    NothingToMigrate {
        /// Machine-readable reason, one of `alreadyMigrated`,
        /// `notDetected`, `unresolved`. The GUI branches on it to pick
        /// between "nothing left to do" and "we could not find the old
        /// data — try again or pick a folder yourself"; `reason` stays
        /// the human sentence.
        kind: String,
        reason: String,
        detected: String,
    },
    /// A legacy data directory exists and holds a database; the copy
    /// can start. `bytes` is the total size to transfer.
    ///
    /// `targetOccupied` means the current data directory already holds
    /// files. The migration merges in that case (rows go in with
    /// `INSERT OR IGNORE`, files are skipped when the name exists), so
    /// the GUI shows a merge hint rather than a refusal.
    ///
    /// `incremental` means a migration already ran here and the legacy
    /// side has grown since (new conversations, new files). The copy is
    /// additive only — nothing already in this directory is touched —
    /// so the GUI relabels the button as a sync instead of hiding it.
    Migratable {
        source: String,
        target: String,
        bytes: u64,
        target_occupied: bool,
        incremental: bool,
    },
    /// A legacy directory exists but holds no `workbench.db`, so it is
    /// almost certainly a leftover or empty install. Not worth copying.
    SourceIncomplete { source: String },
}

/// Progress payload broadcast during the copy.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationProgress {
    /// 0–100 percentage of bytes copied.
    percent: u32,
    /// Short human-readable phase: `scanning`, `copying`, `done`.
    phase: String,
}

impl LegacyMigrationProgress {
    fn emit<R: Runtime>(app: &AppHandle<R>, percent: u32, phase: &str) {
        let _ = app.emit(
            PROGRESS_EVENT,
            LegacyMigrationProgress {
                percent,
                phase: phase.to_string(),
            },
        );
    }
}

/// Progress sink threaded through the migration core.
///
/// `None` means "nobody is listening" — a headless CLI run or a unit
/// test passes `None` and the work proceeds silently. The Tauri command
/// passes a closure that broadcasts `legacy-migration-progress` events,
/// so the GUI and headless runs share one code path.
pub type ProgressSink<'a> = Option<&'a (dyn Fn(u32, &str) + Sync)>;

/// Adapt an `AppHandle` into a [`ProgressSink`].
fn gui_progress<R: Runtime>(app: &AppHandle<R>) -> impl Fn(u32, &str) + Sync + '_ {
    move |percent, phase| LegacyMigrationProgress::emit(app, percent, phase)
}

fn report(progress: ProgressSink<'_>, percent: u32, phase: &str) {
    if let Some(sink) = progress {
        sink(percent, phase);
    }
}

/// Resolve the legacy (`app.galley`) data directory without needing an
/// `AppHandle`, mirroring `app_paths::app_config_dir`.
fn legacy_config_dir() -> Option<PathBuf> {
    BaseDirs::new().map(|dirs| dirs.config_dir().join(app_paths::LEGACY_APP_IDENTIFIER))
}

/// Resolve the current (`app.sirius`) data directory.
fn current_config_dir() -> Option<PathBuf> {
    app_paths::app_config_dir()
}

/// True when `rel` (relative to the data root) names an excluded
/// subtree. Shared by the size estimate and the copy so both agree.
fn is_excluded(rel: &Path, excluded: &[&[&str]]) -> bool {
    excluded.iter().any(|ex| {
        rel.components().count() == ex.len()
            && ex
                .iter()
                .zip(rel.components())
                .all(|(want, got)| got.as_os_str() == std::ffi::OsStr::new(want))
    })
}

/// Total size in bytes of the files that will be copied, honouring the
/// exclusion list. Returns `None` when the directory cannot be walked.
fn estimate_size(source: &Path, excluded: &[&[&str]]) -> Option<u64> {
    let mut total = 0_u64;
    let mut stack = vec![(source.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries {
            let entry = entry.ok()?;
            let entry_rel = rel.join(entry.file_name());
            if is_excluded(&entry_rel, excluded) {
                continue;
            }
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                stack.push((entry.path(), entry_rel));
            } else if file_type.is_file() {
                total += entry.metadata().ok()?.len();
            }
        }
    }
    Some(total)
}

/// Probe whether a migration is possible and worth running.
/// Probe whether a migration is possible and worth running.
///
/// `source_dir` lets the user point at any old data directory by hand
/// (the `从 Galley 迁移` block in Settings → Runtime), for the case
/// where the previous app kept its data somewhere else — a different
/// drive, a restored backup, another home folder.
#[tauri::command]
pub fn probe_legacy_migration(source_dir: Option<String>) -> LegacyMigrationProbe {
    let Some(target) = current_config_dir() else {
        return LegacyMigrationProbe::NothingToMigrate {
            kind: "unresolved".into(),
            reason: "无法解析当前数据目录".into(),
            detected: String::new(),
        };
    };
    let Some(source) = resolve_source(source_dir.as_deref()) else {
        return LegacyMigrationProbe::NothingToMigrate {
            kind: "unresolved".into(),
            reason: "无法解析遗留数据目录".into(),
            detected: String::new(),
        };
    };
    let detected = source.display().to_string();

    // Already migrated? A marker records the legacy side's fingerprint at
    // the time of the last run. If the legacy directory has grown since
    // (the old app kept running and wrote new conversations), we offer a
    // *sync* rather than refusing: the copy is additive only.
    let marker = read_marker(&target);
    let fingerprint = source_fingerprint(&source);
    if matches!(
        classify_marker(marker.as_ref(), &fingerprint),
        MarkerVerdict::AlreadySynced
    ) {
        return LegacyMigrationProbe::NothingToMigrate {
            kind: "alreadyMigrated".into(),
            reason: "上次迁移后旧数据没有变化".into(),
            detected,
        };
    }
    // A marker that is *not* an exact match means one of two things:
    // the legacy side grew since the last run, or the marker predates
    // fingerprints. Either way the copy is additive, so the GUI offers a
    // sync — `incremental` only changes the wording of the button.
    let incremental = marker.is_some();
    // Legacy directory not present at all.
    if !source.exists() {
        return LegacyMigrationProbe::NothingToMigrate {
            kind: "notDetected".into(),
            reason: "未检测到旧版数据目录".into(),
            detected,
        };
    }
    // A legacy directory without a database is not user data.
    if !source.join(app_paths::DB_FILENAME).exists() {
        return LegacyMigrationProbe::SourceIncomplete {
            source: source.display().to_string(),
        };
    }
    // A non-empty target is no longer a refusal: the copy merges
    // (rows via INSERT OR IGNORE, files only when absent). The GUI
    // tells the user it will be a merge.
    let target_occupied = target
        .exists()
        && fs::read_dir(&target)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);

    let bytes = match estimate_size(&source, EXCLUDED_DIRS) {
        Some(bytes) => bytes,
        None => {
            return LegacyMigrationProbe::NothingToMigrate {
                kind: "notDetected".into(),
                reason: "无法统计遗留数据大小".into(),
                detected,
            }
        }
    };
    LegacyMigrationProbe::Migratable {
        source: source.display().to_string(),
        target: target.display().to_string(),
        bytes,
        target_occupied,
        incremental,
    }
}

/// Turn an optional user-picked directory into the source to migrate.
/// An explicitly chosen path wins over the default legacy location; an
/// explicit but unusable path is reported as missing (rather than
/// silently falling back to the default), so the GUI can say what went
/// wrong.
fn resolve_source(source_dir: Option<&str>) -> Option<PathBuf> {
    match source_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => legacy_config_dir(),
    }
}

/// Copy the legacy data directory into the current one, broadcasting
/// percentage progress as it goes.
///
/// **Why this is not a directory copy of `workbench.db`.** Two hard
/// constraints rule out copying the database file wholesale:
///
/// 1. The SQL plugin has already opened and migrated the *current*
///    `workbench.db` by the time the GUI can call this, so the file is
///    locked by a live connection and cannot be replaced underneath it.
/// 2. `sqlx` validates applied migration versions against the local
///    list with `ignore_missing = false`; a legacy database carrying
///    versions this build does not know would crash the next startup
///    with `VersionMissing`. Legacy schema quirks (a table whose
///    migration was recorded by a different app) would likewise leave
///    expected columns missing.
///
/// So the database is transferred **row by row** into the already
/// migrated schema: for every table in both databases, insert the
/// columns they share. Tables that exist only in the legacy database
/// are skipped (this build's schema does not want them), and
/// `_sqlx_migrations` is deliberately never copied — the current
/// database keeps its own migration ledger. This is version-agnostic
/// and cannot produce the missing-column failure.
///
/// Everything else in the data directory (attachments, prefs, JSON
/// state) is copied as files.
///
/// Fails fast if the probe conditions are not met, so the GUI can
/// surface a meaningful error instead of a half-completed directory.
/// The migration itself, free of Tauri types so the headless CLI (and
/// tests) can drive the exact same code path the GUI uses.
///
/// `progress` receives `(percent, phase)` updates; pass `None` for a
/// silent run.
pub async fn migrate_legacy_data(
    galley: &SqliteGalley,
    source: &Path,
    target: &Path,
    progress: ProgressSink<'_>,
) -> Result<u64, String> {
    // A marker no longer blocks work: the copy is additive (rows go in
    // with `INSERT OR IGNORE`, files are only written when absent), so a
    // second run tops up whatever the old app wrote since the first one.
    // The marker is rewritten afterwards with the fresh fingerprint.
    if !source.exists() {
        return Err("未检测到 galley 数据目录".to_string());
    }
    let source_db = source.join(app_paths::DB_FILENAME);
    if !source_db.exists() {
        return Err("galley 数据目录中没有 workbench.db，无法迁移".to_string());
    }

    // The legacy scratch tree is never user data; skip it so the copy
    // cannot pick up gigabytes of throwaway state.
    let file_bytes = estimate_files_only(source, EXCLUDED_DIRS).unwrap_or(0);

    report(progress, 0, "database");
    let rows = import_database(galley, &source_db, progress)
        .await
        .map_err(|e| format!("导入数据库失败：{e}"))?;

    report(progress, 40, "copying");
    let mut copied = 0_u64;
    let total = file_bytes.max(1);
    let mut last_emitted = 40_u32;
    copy_files_with_progress(
        source,
        target,
        Path::new(""),
        EXCLUDED_DIRS,
        &mut copied,
        total,
        progress,
        &mut last_emitted,
    )
    .map_err(|e| format!("复制文件失败：{e}"))?;

    write_marker(target, source_fingerprint(source))
        .map_err(|e| format!("写入标记失败：{e}"))?;

    report(progress, 100, "done");
    Ok(rows)
}

/// Copy the legacy data directory into the current one, broadcasting
/// percentage progress as it goes. See [`migrate_legacy_data`] for the
/// `workbench.db`-is-copied-row-by-row rationale.
#[tauri::command]
pub async fn run_legacy_migration<R: Runtime>(
    app: AppHandle<R>,
    galley: State<'_, SqliteGalley>,
    source_dir: Option<String>,
) -> Result<(), String> {
    let source =
        resolve_source(source_dir.as_deref()).ok_or_else(|| "无法定位要迁移的数据目录".to_string())?;
    let target = current_config_dir().ok_or_else(|| "无法定位 Sirius 数据目录".to_string())?;
    let sink = gui_progress(&app);
    migrate_legacy_data(&galley, &source, &target, Some(&sink))
        .await
        .map(|_| ())
}

/// Take over a previous install's data directory at startup, before the
/// SQL plugin opens anything.
///
/// Why this exists: renaming the bundle identifier moved the data
/// directory from `app.galley` to `app.sirius`. Every existing install
/// therefore starts against an *empty* directory, and the GUI — seeing
/// no models configured — drops the user into onboarding, which reads
/// exactly like "the upgrade deleted all my data". The migration used
/// to be reachable only as a button in Settings, which nobody finds
/// from an onboarding screen. Upgrading must be invisible: the old
/// directory is adopted here, on the first launch, and the app opens
/// on the user's own conversations.
///
/// Two shapes, because both states occur in the wild:
///
/// * **Nothing on the new side yet** (the normal upgrade path): the
///   whole directory is copied byte for byte. Fast, exact, and the
///   schema ledger travels with it — verified against a real 0.6.6
///   install: all 44 recorded migrations match the bundled SQL
///   checksums, so the plugin only has to run the newer ones.
/// * **The new side already exists but is empty** (the user already
///   started the broken build once and got dropped into onboarding):
///   the directory cannot be replaced wholesale without destroying
///   whatever the new build wrote, so rows are merged in instead.
///
/// A marker file records the adoption. It is the *only* thing that
/// makes this a one-shot: a user who deliberately starts fresh must
/// not get their old data resurrected on every launch.
/// Same decision tree as [`adopt_legacy_data_on_startup`], but with the
/// directories supplied by the caller — production passes the resolved
/// config dirs, tests pass fixture trees. Kept as one function so the
/// tested code *is* the shipped code.
pub(crate) fn adopt_legacy_data_into(
    source: Option<&Path>,
    target: Option<&Path>,
) {
    let Some(target) = target else {
        return;
    };
    if target.join(MIGRATION_MARKER).exists() {
        return;
    }
    let Some(source) = source else {
        return;
    };
    if !source.join(app_paths::DB_FILENAME).is_file() {
        return;
    }

    if !target.exists() || is_dir_empty(&target) {
        if !source_migrations_compatible(source) {
            eprintln!(
                "[adopt] legacy database {src} has diverged migrations (e.g. official Galley 0.7.x); \
                 skipping whole-directory copy and deferring to post-open row merge",
                src = source.display()
            );
            return;
        }
        match copy_dir_whole(&source, &target) {
            Ok(copied) => {
                eprintln!(
                    "[adopt] copied legacy data {src} -> {dst} ({copied} files)",
                    src = source.display(),
                    dst = target.display()
                );
                stamp_adopted(&source, &target);
            }
            Err(e) => eprintln!("[adopt] whole-directory copy failed: {e}"),
        }
        return;
    }

    // The new directory already holds something. Only continue when it
    // is a pristine post-onboarding database with no conversations of
    // its own; anything else means this install has real user data and
    // must not be touched.
    match target_session_count(target) {
        Ok(0) => {}
        Ok(_) => return,
        Err(e) => {
            eprintln!("[adopt] cannot inspect target database: {e}");
            return;
        }
    }
    let source_owned = source.to_path_buf();
    let target_owned = target.to_path_buf();
    let result = run_on_private_runtime(move || {
        tauri::async_runtime::block_on(async move {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(target_owned.join(app_paths::DB_FILENAME))
                .create_if_missing(false);
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(2)
                .connect_with(opts)
                .await
                .map_err(|e| e.to_string())?;
            let galley = crate::db::SqliteGalley::from_pool(pool);
            migrate_legacy_data(&galley, &source_owned, &target_owned, None)
                .await
                .map_err(|e| e.to_string())
        })
    });
    match result {
        Ok(rows) => {
            eprintln!("[adopt] merged {rows} legacy rows into empty install");
            stamp_adopted(&source, &target);
        }
        Err(e) => eprintln!("[adopt] row merge failed: {e}"),
    }
}

/// Entry point wired into `app_setup`: silently adopt the previous
/// install's data directory before the SQL plugin opens anything.
pub fn adopt_legacy_data_on_startup() {
    let target = current_config_dir();
    let source = legacy_config_dir();
    if target.is_none() || source.is_none() {
        return;
    }
    adopt_legacy_data_into(source.as_deref(), target.as_deref());
}

/// Post-open adoption path wired into `app_setup` right after
/// `open_shared_galley`: handles legacy installs whose `_sqlx_migrations`
/// diverged from Sirius (such as official Galley 0.7.x, where migration
/// 043+ differs from Sirius's numbering) and therefore skipped
/// whole-directory copy on pre-open startup.
///
/// Runs only when no adoption marker exists, the legacy DB exists, and
/// the freshly opened Sirius DB still has zero sessions. Uses the same
/// column-intersecting row merge (`migrate_legacy_data`) as the manual
/// migration action, then writes the adoption marker.
pub fn adopt_legacy_data_post_open(galley: &SqliteGalley) {
    let target = current_config_dir();
    let source = legacy_config_dir();
    if target.is_none() || source.is_none() {
        return;
    }
    tauri::async_runtime::block_on(adopt_legacy_data_into_open_db(
        source.as_deref(),
        target.as_deref(),
        galley,
    ));
}

/// Testable core of [`adopt_legacy_data_post_open`].
pub(crate) async fn adopt_legacy_data_into_open_db(
    source: Option<&Path>,
    target: Option<&Path>,
    galley: &SqliteGalley,
) {
    let Some(target) = target else {
        return;
    };
    if target.join(MIGRATION_MARKER).exists() {
        return;
    }
    let Some(source) = source else {
        return;
    };
    if !source.join(app_paths::DB_FILENAME).is_file() {
        return;
    }
    let has_sessions: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions'",
    )
    .fetch_optional(galley.pool())
    .await
    .ok()
    .flatten();
    if has_sessions.is_none() {
        return;
    }
    let existing_sessions: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(galley.pool())
        .await
    {
        Ok(n) => n,
        Err(e) => {
            eprintln!("[adopt] post-open cannot inspect target sessions: {e}");
            return;
        }
    };
    if existing_sessions > 0 {
        return;
    }
    match migrate_legacy_data(galley, source, target, None).await {
        Ok(rows) => {
            eprintln!("[adopt] post-open merged {rows} legacy rows into fresh Sirius database");
            stamp_adopted(source, target);
        }
        Err(e) => eprintln!("[adopt] post-open row merge failed: {e}"),
    }
}

/// Check whether every migration recorded in `source/workbench.db`'s
/// `_sqlx_migrations` table exists in Sirius's bundled migration list
/// with the exact same SQLx checksum.
///
/// - Returns `true` when `_sqlx_migrations` does not exist (e.g. bare/empty
///   DB or legacy test fixtures) or when every recorded `(version, checksum)`
///   matches Sirius's `db_migrations::all()`.
/// - Returns `false` when the source DB contains unknown migration versions
///   (e.g. official Galley 0.7.x's 048..057) or a version whose checksum
///   diverged from Sirius (e.g. official 043..047), or if the DB cannot be
///   inspected.
fn source_migrations_compatible(source: &Path) -> bool {
    let db_path = source.join(app_paths::DB_FILENAME);
    let bundled: HashMap<i64, Vec<u8>> = db_migrations::all()
        .into_iter()
        .map(|m| {
            let kind = match m.kind {
                MigrationKind::Up => MigrationType::ReversibleUp,
                MigrationKind::Down => MigrationType::ReversibleDown,
            };
            let checksum = SqlxMigration::new(
                m.version,
                Cow::Borrowed(m.description),
                kind,
                Cow::Borrowed(m.sql),
                false,
            )
            .checksum
            .into_owned();
            (m.version, checksum)
        })
        .collect();

    let result = run_on_private_runtime(move || {
        tauri::async_runtime::block_on(async move {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db_path)
                .read_only(true);
            let mut conn = sqlx::SqliteConnection::connect_with(&opts)
                .await
                .map_err(|e| e.to_string())?;
            let has_table: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
            )
            .fetch_optional(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
            if has_table.is_none() {
                return Ok(true);
            }
            let rows: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations")
                    .fetch_all(&mut conn)
                    .await
                    .map_err(|e| e.to_string())?;
            for (version, checksum) in rows {
                match bundled.get(&version) {
                    Some(expected) if expected == &checksum => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        })
    });

    match result {
        Ok(compatible) => compatible,
        Err(e) => {
            eprintln!("[adopt] could not inspect legacy _sqlx_migrations: {e}");
            false
        }
    }
}

/// Count the conversations already in the target database. Missing
/// file, missing table, or an unreadable database all surface as `Err`
/// so the caller can leave the directory alone rather than guess.
fn target_session_count(target: &Path) -> Result<i64, String> {
    let db = target.join(app_paths::DB_FILENAME);
    if !db.is_file() {
        return Ok(0);
    }
    run_on_private_runtime(move || {
        tauri::async_runtime::block_on(async move {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(false);
            let mut conn: sqlx::SqliteConnection = sqlx::Connection::connect_with(&opts)
                .await
                .map_err(|e| e.to_string())?;
            let has_table: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions'",
            )
            .fetch_optional(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
            if has_table.is_none() {
                return Ok(0);
            }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
                .fetch_one(&mut conn)
                .await
                .map_err(|e| e.to_string())?;
            Ok(count)
        })
    })
}

/// Run `f` on a fresh thread with its own single-threaded tokio
/// runtime. Both call sites below run async sqlx work from *sync*
/// startup code, and neither can assume an ambient runtime: the Tauri
/// runtime is not guaranteed to be up this early, while `#[tokio::test]`
/// workers make any nested `block_on` panic. A dedicated thread is
/// legal everywhere and cheap — these paths run at most a handful of
/// times per process.
fn run_on_private_runtime<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let _guard = rt.enter();
        f()
    })
    .join()
    .map_err(|_| "private runtime thread panicked".to_string())?
}

/// True when `dir` exists and holds no entries at all.
fn is_dir_empty(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
}

/// Copy a directory tree verbatim. The bundled engine's scratch space
/// (`managed-ga-state/temp`) is skipped: it is regenerated state, not
/// user data, and on a real install it can be several hundred MB.
fn copy_dir_whole(src: &Path, dst: &Path) -> std::io::Result<u64> {
    let mut copied = 0_u64;
    let mut stack = vec![(src.to_path_buf(), PathBuf::new())];
    fs::create_dir_all(dst)?;
    while let Some((dir, rel)) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let entry_rel = rel.join(entry.file_name());
            if is_excluded(&entry_rel, EXCLUDED_DIRS) {
                continue;
            }
            let file_type = entry.file_type()?;
            let to = dst.join(&entry_rel);
            if file_type.is_dir() {
                fs::create_dir_all(&to)?;
                stack.push((entry.path(), entry_rel));
            } else if file_type.is_file() {
                fs::copy(entry.path(), &to)?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

/// Record the adoption so later launches leave both directories alone.
/// A failure here is logged, not fatal: the worst case is one more
/// merge attempt on the next start, which is additive and harmless.
fn stamp_adopted(source: &Path, target: &Path) {
    if let Err(e) = write_marker(target, source_fingerprint(source)) {
        eprintln!("[adopt] could not write marker: {e}");
    }
}

/// Tables that must never travel between databases: the migration
/// ledger belongs to whichever build owns the file.
const NEVER_COPY_TABLES: &[&str] = &["_sqlx_migrations"];

/// True for the database file and its WAL/shm sidecars, which are
/// transferred through SQL rather than字节 copy.
fn is_database_file(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name == app_paths::DB_FILENAME
        || name == format!("{}-wal", app_paths::DB_FILENAME)
        || name == format!("{}-shm", app_paths::DB_FILENAME)
}

/// Bytes of the non-database files that will be copied, honouring the
/// exclusion list and skipping the database sidecars.
fn estimate_files_only(source: &Path, excluded: &[&[&str]]) -> Option<u64> {
    let mut total = 0_u64;
    let mut stack = vec![(source.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries {
            let entry = entry.ok()?;
            let entry_rel = rel.join(entry.file_name());
            if is_excluded(&entry_rel, excluded) {
                continue;
            }
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                stack.push((entry.path(), entry_rel));
            } else if file_type.is_file() && !is_database_file(&entry.file_name()) {
                total += entry.metadata().ok()?.len();
            }
        }
    }
    Some(total)
}

/// Copy every shared row of every shared table from the attached
/// legacy database into the current one, inside a single transaction so
/// a failure leaves nothing half-imported.
///
/// Returns the number of rows inserted.
async fn import_database(
    galley: &SqliteGalley,
    legacy_db: &Path,
    progress: ProgressSink<'_>,
) -> Result<u64, sqlx::Error> {
    let pool = galley.pool();
    let mut conn = pool.acquire().await?;

    // `ATTACH` takes a literal, not a bound parameter, in the SQLx
    // SQLite driver. Paths come from our own resolver, and single
    // quotes are the only character that needs doubling.
    let quoted = legacy_db.display().to_string().replace('\'', "''");
    sqlx::query(&format!("ATTACH DATABASE '{quoted}' AS legacy_galley"))
        .execute(&mut *conn)
        .await?;

    let result = copy_all_tables(&mut conn, progress).await;

    // Detach regardless of outcome so a retry starts from a clean
    // connection (the pool hands the same connection back out).
    let _ = sqlx::query("DETACH DATABASE legacy_galley")
        .execute(&mut *conn)
        .await;

    result
}

/// The body of the import, factored out so `import_database` can always
/// detach — including on the error path.
async fn copy_all_tables(
    conn: &mut sqlx::SqliteConnection,
    progress: ProgressSink<'_>,
) -> Result<u64, sqlx::Error> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&mut *conn)
    .await?;

    // Count first so the bar moves by rows, not by "finished".
    let mut total_rows = 0_i64;
    for table in &tables {
        if NEVER_COPY_TABLES.contains(&table.as_str()) {
            continue;
        }
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM legacy_galley.sqlite_master WHERE type='table' AND name = ?",
        )
        .bind(table)
        .fetch_optional(&mut *conn)
        .await?;
        if exists.is_none() {
            continue;
        }
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM legacy_galley.\"{}\"",
            table.replace('"', "\"\"")
        ))
        .fetch_one(&mut *conn)
        .await?;
        total_rows += count;
    }

    // FTS5 virtual tables keep their data in `"<name>_data"`,
    // `_idx`, `_content`, `_docsize` and `_config` shadow tables. Those
    // are an implementation detail of the index: writing them directly
    // corrupts it. The virtual table itself accepts plain INSERTs and
    // rebuilds the index, so we copy that one and skip its shadows.
    let virtual_tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_master \
         WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL TABLE%'",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut shadow_tables: HashSet<String> = HashSet::new();
    for name in &virtual_tables {
        for suffix in ["_data", "_idx", "_content", "_docsize", "_config"] {
            shadow_tables.insert(format!("{name}{suffix}"));
        }
    }

    // Rows arrive in `sqlite_master` order, which is not a valid
    // dependency order: `messages` sorts before `sessions`, so any
    // child row whose parent is not copied yet trips a foreign-key
    // error mid-import. PRAGMA foreign_keys cannot be toggled inside a
    // transaction, so turn enforcement off for this connection and
    // verify the whole database with `foreign_key_check` before
    // committing — a broken import still fails, but with a clear
    // diagnosis instead of an opaque constraint error.
    let fk_was_on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    if fk_was_on != 0 {
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await?;
    }

    // The database phase is 1–40 %: the first point is emitted *before*
    // the heaviest table runs, so the bar leaves 0 immediately. Without
    // it an 855 MB `messages` table with 74k rows kept the GUI at 0 for
    // the whole single-statement insert, which read as "the migration
    // button does nothing".
    report(progress, 1, "database");

    let mut tx = conn.begin().await?;
    let mut done = 0_i64;
    let denom = total_rows.max(1);
    // Per-table granularity: a big table is one `INSERT … SELECT`, so
    // besides the row-based percentage we always advance one step when a
    // table finishes — otherwise a handful of huge tables (or a legacy
    // db whose row count we could not read) leaves the bar frozen.
    let copyable_tables = tables
        .iter()
        .filter(|t| {
            !NEVER_COPY_TABLES.contains(&t.as_str()) && !shadow_tables.contains(*t)
        })
        .count()
        .max(1);
    let mut tables_done = 0_usize;
    let mut last_emitted = 1_u32;

    for table in &tables {
        if NEVER_COPY_TABLES.contains(&table.as_str()) || shadow_tables.contains(table) {
            continue;
        }
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM legacy_galley.sqlite_master WHERE type='table' AND name = ?",
        )
        .bind(table)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_none() {
            continue;
        }

        // Column lists come from the connection, not the transaction,
        // so resolve them before the insert.
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'main')")
            .bind(table)
            .fetch_all(&mut *tx)
            .await?;
        let legacy_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'legacy_galley')")
                .bind(table)
                .fetch_all(&mut *tx)
                .await?;
        let legacy_set: std::collections::HashSet<String> = legacy_columns.into_iter().collect();
        let shared: Vec<String> = columns
            .into_iter()
            .filter(|c| legacy_set.contains(c))
            .collect();
        if shared.is_empty() {
            continue;
        }

        let list = shared
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        // `INSERT OR IGNORE` only dedupes when the target has a UNIQUE
        // constraint. Ordinary tables have one (a primary key), but FTS5
        // virtual tables do not: they accept every row we hand them. On
        // the second run — the "sync new data" path users hit after the
        // first import — that appended a second copy of all 57k index
        // rows and every search hit came back twice, while the shadow
        // tables (skipped below) stayed consistent so nothing looked
        // wrong. Filter on the natural key instead.
        let table_ident = table.replace('"', "\"\"");
        let natural_key = if virtual_tables.iter().any(|v| v == table) {
            ["message_id", "id"]
                .iter()
                .find(|c| shared.iter().any(|s| s == *c))
                .map(|c| c.replace('"', "\"\""))
        } else {
            None
        };
        let sql = match natural_key {
            Some(col) => format!(
                "INSERT OR IGNORE INTO main.\"{t}\" ({list}) \
                 SELECT {list} FROM legacy_galley.\"{t}\" \
                 WHERE \"{c}\" NOT IN (SELECT \"{c}\" FROM main.\"{t}\")",
                t = table_ident,
                list = list,
                c = col
            ),
            None => format!(
                "INSERT OR IGNORE INTO main.\"{t}\" ({list}) SELECT {list} FROM legacy_galley.\"{t}\"",
                t = table_ident,
                list = list
            ),
        };
        let inserted = sqlx::query::<Sqlite>(&sql).execute(&mut *tx).await?;
        done += inserted.rows_affected() as i64;
        tables_done += 1;

        // 1–40 % is the database phase; finished here means "up to the
        // handoff point the file copy continues from". Two wrinkles
        // forced the shape below:
        //   * message ids arrive in `sqlite_master` name order, so the
        //     single giant `messages` table can land first and take the
        //     bar straight to 40 % — visually nothing for the rest.
        //   * a legacy database whose tables we could not count would
        //     keep `denom` at 1 and the bar at 0 forever.
        // So take the row share *and* the table share, and always advance
        // at least one point per finished table.
        let row_pct = 1 + (done.max(0) as u128 * 39 / denom as u128) as u32;
        let table_pct = 1 + (tables_done as u128 * 39 / copyable_tables as u128) as u32;
        let percent = row_pct.min(table_pct).clamp(1, 40);
        if percent > last_emitted {
            report(progress, percent, "database");
            last_emitted = percent;
        }
    }

    // Verify before committing: with enforcement off during the copy,
    // the check below is the only thing standing between a bad import
    // and a corrupt target. Any violation aborts the transaction.
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&mut *tx)
        .await?;
    if violations > 0 {
        tx.rollback().await?;
        if fk_was_on != 0 {
            let _ = sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await;
        }
        return Err(sqlx::Error::Protocol(format!(
            "导入后外键校验失败：{violations} 行引用了不存在的父行"
        )));
    }

    tx.commit().await?;
    if fk_was_on != 0 {
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await?;
    }
    Ok(done.max(0) as u64)
}

/// Recursive file copy that emits throttled progress in the 40–99 %
/// band. Skips the database sidecars (transferred via SQL) and any
/// excluded subtree. Existing destination files are never overwritten,
/// so a retry after a partial run cannot clobber newer data.
fn copy_files_with_progress(
    src: &Path,
    dst: &Path,
    rel: &Path,
    excluded: &[&[&str]],
    copied: &mut u64,
    total: u64,
    progress: ProgressSink<'_>,
    last_emitted: &mut u32,
) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let entry_rel = rel.join(entry.file_name());

        if is_excluded(&entry_rel, excluded) {
            continue;
        }

        if file_type.is_dir() {
            copy_files_with_progress(
                &from,
                &to,
                &entry_rel,
                excluded,
                copied,
                total,
                progress,
                last_emitted,
            )?;
        } else if file_type.is_file() {
            if is_database_file(&entry.file_name()) {
                continue;
            }
            let size = entry.metadata()?.len();
            if !to.exists() {
                fs::copy(&from, &to)?;
            }
            *copied = copied.saturating_add(size);
            let percent = 40 + ((*copied as u128 * 59 / total as u128) as u32).min(59);
            // Every file that moves the bar counts. Previously the bar
            // only moved in 2-point steps, which on a 3 GB attachments
            // tree meant long stretches of a frozen number; a directory
            // of 3000 small files could stay put while bytes were in
            // fact being copied.
            if percent > *last_emitted {
                report(progress, percent, "copying");
                *last_emitted = percent;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(path: &Path, body: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn estimate_size_skips_excluded_dirs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_file(&root.join("workbench.db"), &[0u8; 100]);
        write_file(&root.join("managed-ga-state/temp/junk.bin"), &[0u8; 10_000]);
        let size = estimate_size(root, EXCLUDED_DIRS).unwrap();
        // The probe counts the whole directory; the db file itself is
        // part of that estimate.
        assert_eq!(size, 100);
    }

    #[test]
    fn estimate_files_only_skips_the_database_and_sidecars() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_file(&root.join("workbench.db"), &[0u8; 100]);
        write_file(&root.join("workbench.db-wal"), &[0u8; 50]);
        write_file(&root.join("attachments/a.png"), &[0u8; 7]);
        let size = estimate_files_only(root, EXCLUDED_DIRS).unwrap();
        assert_eq!(size, 7);
    }

    #[test]
    fn database_sidecars_are_recognised() {
        assert!(is_database_file(std::ffi::OsStr::new("workbench.db")));
        assert!(is_database_file(std::ffi::OsStr::new("workbench.db-wal")));
        assert!(is_database_file(std::ffi::OsStr::new("workbench.db-shm")));
        assert!(!is_database_file(std::ffi::OsStr::new("workbench.db.bak")));
    }

    /// The user can point the migration at a folder that is not the
    /// default `app.galley` location (a backup on another disk, a copy
    /// of a dead machine). An explicit path wins; blank or missing
    /// input falls back to the detected legacy directory, which is what
    /// keeps the default flow unchanged.
    #[test]
    fn explicit_source_dir_overrides_the_detected_one() {
        let dir = TempDir::new().unwrap();
        let picked = dir.path().join("from-backup");
        let resolved = resolve_source(Some(picked.to_str().unwrap())).unwrap();
        assert_eq!(resolved, picked);

        // Whitespace-only input is not a path: it must fold back to
        // the detected legacy directory rather than resolve to "".
        let blank = resolve_source(Some("   ")).unwrap();
        assert_eq!(blank, resolve_source(None).unwrap());
    }

    #[test]
    fn marker_round_trips_the_source_fingerprint() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();

        // A marker written by an older build has no fingerprint: it still
        // proves "a migration happened" but never matches a real source,
        // so a later probe offers a sync instead of hiding the action.
        fs::write(target.join(MIGRATION_MARKER), "migrated\n").unwrap();
        let legacy = read_marker(&target).unwrap();
        assert!(legacy.fingerprint.is_none());

        // A fresh marker stores the fingerprint and reads back identically,
        // which is what lets the probe say "nothing new since last time".
        let fp = SourceFingerprint {
            db_size: 4096,
            db_mtime: 1_700_000_000,
            files: 12,
            bytes: 98_765,
        };
        write_marker(&target, fp.clone()).unwrap();
        let fresh = read_marker(&target).unwrap();
        assert_eq!(fresh.fingerprint.as_ref(), Some(&fp));
    }

    /// FTS5 virtual tables have no UNIQUE constraint, so `INSERT OR
    /// IGNORE` does not dedupe them. Re-running the import (the "sync
    /// new data" button) appended a second copy of every index row and
    /// each search hit came back twice. Guard the natural key instead.
    #[tokio::test]
    async fn a_second_run_does_not_duplicate_full_text_index_rows() {
        use sqlx::sqlite::SqlitePoolOptions;
        use sqlx::SqlitePool;

        let dir = TempDir::new().unwrap();
        let current_path = dir.path().join("current_fts.db");
        let legacy_path = dir.path().join("legacy_fts.db");

        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}?mode=rwc", current_path.display()))
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE messages (id TEXT PRIMARY KEY, content TEXT)",
            "CREATE VIRTUAL TABLE messages_fts USING fts5(\
                 message_id UNINDEXED, body, tokenize = 'trigram')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }

        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            for sql in [
                "CREATE TABLE messages (id TEXT PRIMARY KEY, content TEXT)",
                "CREATE VIRTUAL TABLE messages_fts USING fts5(\
                     message_id UNINDEXED, body, tokenize = 'trigram')",
                "INSERT INTO messages VALUES ('m1', 'first')",
                "INSERT INTO messages_fts (message_id, body) VALUES ('m1', 'first')",
            ] {
                sqlx::query(sql).execute(&legacy).await.unwrap();
            }
            legacy.close().await;
        }

        let galley = crate::db::SqliteGalley::from_pool(pool.clone());
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();
        // Second click, with the old app having written one more message.
        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            sqlx::query("INSERT INTO messages VALUES ('m2', 'second')")
                .execute(&legacy)
                .await
                .unwrap();
            sqlx::query("INSERT INTO messages_fts (message_id, body) VALUES ('m2', 'second')")
                .execute(&legacy)
                .await
                .unwrap();
            legacy.close().await;
        }
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();

        let fts_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts")
            .fetch_one(&pool)
            .await
            .unwrap();
        let distinct: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT message_id) FROM messages_fts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fts_rows, 2, "index rows must not accumulate per sync");
        assert_eq!(distinct, 2, "the new legacy message must still arrive");

        // The index must stay queryable, which rules out the shadow tables
        // having been written twice as well.
        sqlx::query("INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// The second run must top up, not overwrite: rows added to the
    /// legacy database after the first copy arrive, and rows that only
    /// exist in the current database survive untouched.
    #[tokio::test]
    async fn a_second_run_adds_new_rows_and_keeps_local_edits() {
        use sqlx::sqlite::SqlitePoolOptions;
        use sqlx::SqlitePool;

        let dir = TempDir::new().unwrap();
        let current_path = dir.path().join("current3.db");
        let legacy_path = dir.path().join("legacy3.db");

        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}?mode=rwc", current_path.display()))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        // First sync: one legacy conversation.
        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)")
                .execute(&legacy)
                .await
                .unwrap();
            sqlx::query("INSERT INTO conversations VALUES ('c1', 'hello')")
                .execute(&legacy)
                .await
                .unwrap();
            legacy.close().await;
        }
        let galley = crate::db::SqliteGalley::from_pool(pool.clone());
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();

        // The user renames the imported conversation locally, and the old
        // app keeps running and writes one more conversation.
        sqlx::query("UPDATE conversations SET title = 'renamed locally' WHERE id = 'c1'")
            .execute(&pool)
            .await
            .unwrap();
        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            sqlx::query("INSERT INTO conversations VALUES ('c2', 'written later')")
                .execute(&legacy)
                .await
                .unwrap();
            legacy.close().await;
        }

        // Second sync.
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 2, "the new legacy row must be added");

        let local: String = sqlx::query_scalar("SELECT title FROM conversations WHERE id = 'c1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            local, "renamed locally",
            "rows already here must never be overwritten by a later sync"
        );
        pool.close().await;
    }

    /// The three answers a second click can get. This is the user-facing
    /// contract: first run copies, an unchanged legacy side says "already
    /// synced", a grown one offers an additive sync.
    #[test]
    fn classify_marker_covers_first_run_unchanged_and_grown() {
        let fp = SourceFingerprint {
            db_size: 100,
            db_mtime: 1_700_000_000,
            files: 5,
            bytes: 2048,
        };

        // First click ever: nothing recorded yet.
        assert_eq!(classify_marker(None, &fp), MarkerVerdict::FirstRun);

        // Second click, old app wrote nothing new.
        let same = MigrationMarker {
            fingerprint: Some(fp.clone()),
        };
        assert_eq!(
            classify_marker(Some(&same), &fp),
            MarkerVerdict::AlreadySynced
        );

        // Second click after the old app added a conversation: the size
        // or mtime moves, so the fingerprint no longer matches.
        let grown = SourceFingerprint {
            db_size: fp.db_size + 4096,
            ..fp.clone()
        };
        assert_eq!(
            classify_marker(Some(&same), &grown),
            MarkerVerdict::OutOfDate
        );

        // A marker from a build without fingerprints cannot prove the
        // legacy side is unchanged, so it must stay syncable.
        let legacy_marker = MigrationMarker { fingerprint: None };
        assert_eq!(
            classify_marker(Some(&legacy_marker), &fp),
            MarkerVerdict::OutOfDate
        );
    }

    #[test]
    fn copy_files_never_overwrites_what_is_already_there() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");

        write_file(&src.join("sop").join("keep.md"), b"legacy version");
        write_file(&src.join("sop").join("only-legacy.md"), b"new from legacy");
        // A file the user edited inside Sirius after the first migration.
        write_file(&dst.join("sop").join("keep.md"), b"edited locally");

        let mut copied = 0u64;
        let mut last = 0u32;
        let total = estimate_files_only(&src, EXCLUDED_DIRS).unwrap();
        copy_files_with_progress(
            &src,
            &dst,
            Path::new(""),
            EXCLUDED_DIRS,
            &mut copied,
            total,
            None,
            &mut last,
        )
        .unwrap();

        let kept = fs::read_to_string(dst.join("sop").join("keep.md")).unwrap();
        assert_eq!(kept, "edited locally", "local edits must survive a sync");
        assert_eq!(
            fs::read_to_string(dst.join("sop").join("only-legacy.md")).unwrap(),
            "new from legacy",
            "files only present in the legacy folder must be added"
        );
    }

    /// matching rows plus things that must NOT travel (a table the
    /// current schema lacks, and the migration ledger). Proves rows
    /// land, unrelated tables are skipped, and the ledger is untouched.
    #[tokio::test]
    async fn import_database_moves_rows_and_skips_foreign_tables() {
        use sqlx::sqlite::SqlitePoolOptions;
        use sqlx::SqlitePool;

        let dir = TempDir::new().unwrap();
        let current_path = dir.path().join("current.db");
        let legacy_path = dir.path().join("legacy.db");

        // Current schema: two tables.
        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}?mode=rwc", current_path.display()))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE _sqlx_migrations (version INTEGER PRIMARY KEY, description TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO _sqlx_migrations (version, description) VALUES (1, 'current')")
            .execute(&pool)
            .await
            .unwrap();

        // Legacy DB: same two tables (different schema version rows),
        // one extra table that this build does not know about.
        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            for sql in [
                "CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)",
                "CREATE TABLE _sqlx_migrations (version INTEGER PRIMARY KEY, description TEXT)",
                "CREATE TABLE only_in_legacy (id TEXT PRIMARY KEY)",
                "INSERT INTO conversations VALUES ('c1', 'hello'), ('c2', 'world')",
                "INSERT INTO _sqlx_migrations VALUES (99, 'legacy')",
                "INSERT INTO only_in_legacy VALUES ('x')",
            ] {
                sqlx::query(sql).execute(&legacy).await.unwrap();
            }
            legacy.close().await;
        }

        let galley = crate::db::SqliteGalley::from_pool(pool.clone());
        let moved = import_database(&galley, &legacy_path, None)
            .await
            .expect("import should succeed");
        assert_eq!(moved, 2, "only the two conversation rows travel");

        let titles: Vec<String> =
            sqlx::query_scalar("SELECT title FROM conversations ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(titles, vec!["hello".to_string(), "world".to_string()]);

        // Ledger belongs to the current build: legacy row 99 must be absent.
        let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(versions, vec![1]);

        // A table the current schema lacks is never created.
        let unknown: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='only_in_legacy'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(unknown.is_none());

        pool.close().await;
    }

    /// Second run against the same data must not duplicate rows
    /// (INSERT OR IGNORE) — the migration is idempotent at row level.
    #[tokio::test]
    async fn import_database_is_idempotent() {
        use sqlx::sqlite::SqlitePoolOptions;
        use sqlx::SqlitePool;

        let dir = TempDir::new().unwrap();
        let current_path = dir.path().join("current2.db");
        let legacy_path = dir.path().join("legacy2.db");

        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}?mode=rwc", current_path.display()))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        {
            let legacy: SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rwc", legacy_path.display()))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT)")
                .execute(&legacy)
                .await
                .unwrap();
            sqlx::query("INSERT INTO conversations VALUES ('c1', 'hello')")
                .execute(&legacy)
                .await
                .unwrap();
            legacy.close().await;
        }

        let galley = crate::db::SqliteGalley::from_pool(pool.clone());
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();
        import_database(&galley, &legacy_path, None)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        pool.close().await;
    }

    /// Fixture: a legacy data dir with a database, an attachment file,
    /// and engine scratch under `managed-ga-state/temp` that must never
    /// travel.
    /// Fixture: a legacy data dir with an empty-but-real database, an
    /// attachment file, and engine scratch under
    /// `managed-ga-state/temp` that must never travel.
    fn make_legacy_dir(root: &Path) -> PathBuf {
        let legacy = root.join("app.galley");
        write_file(&legacy.join("files").join("a.txt"), b"attachment");
        write_file(&legacy.join("managed-ga-state").join("memory").join("m.txt"), b"mem");
        write_file(&legacy.join("managed-ga-state").join("temp").join("junk.bin"), b"j");
        // A real (empty) SQLite database. Plain bytes would fail the
        // attach with SQLITE_NOTADB; sqlite3 is available everywhere
        // this test suite runs.
        let db = legacy.join(app_paths::DB_FILENAME);
        let out = std::process::Command::new("sqlite3")
            .arg(db)
            .arg("SELECT 1;")
            .output()
            .expect("sqlite3 must be installed to run the adopt tests");
        assert!(out.status.success(), "sqlite3 failed: {out:?}");
        legacy
    }

    #[test]
    fn adopt_copies_whole_dir_when_target_missing() {
        let dir = TempDir::new().unwrap();
        let legacy = make_legacy_dir(dir.path());
        let target = dir.path().join("app.sirius");

        adopt_legacy_data_into(Some(&legacy), Some(&target));

        assert!(target.join(app_paths::DB_FILENAME).is_file(), "db travels");
        assert_eq!(
            fs::read_to_string(target.join("files").join("a.txt")).unwrap(),
            "attachment",
            "attachments travel"
        );
        assert!(
            target.join("managed-ga-state").join("memory").join("m.txt").is_file(),
            "memory state travels"
        );
        assert!(
            !target.join("managed-ga-state").join("temp").join("junk.bin").exists(),
            "engine scratch must not travel"
        );
        assert!(
            target.join(MIGRATION_MARKER).is_file(),
            "adoption is recorded so it runs once"
        );

        // Second launch: marker present → nothing happens, even if the
        // legacy side grew meanwhile.
        write_file(&legacy.join("files").join("new.txt"), b"grew");
        adopt_legacy_data_into(Some(&legacy), Some(&target));
        assert!(
            !target.join("files").join("new.txt").exists(),
            "a marked adoption must not run again"
        );
    }

    #[test]
    fn adopt_skips_when_legacy_db_missing() {
        let dir = TempDir::new().unwrap();
        let legacy = dir.path().join("app.galley");
        write_file(&legacy.join("random.txt"), b"no database here");
        let target = dir.path().join("app.sirius");

        adopt_legacy_data_into(Some(&legacy), Some(&target));
        assert!(!target.exists(), "a dir without workbench.db is not user data");
    }

    /// Target already started the new build once (empty sessions table,
    /// some new-build file): rows are merged, local files kept.
    #[tokio::test]
    async fn adopt_merges_rows_into_empty_install() {
        let dir = TempDir::new().unwrap();
        let legacy = make_legacy_dir(dir.path());
        let target = dir.path().join("app.sirius");

        // An empty new-install database with a sessions table, plus a
        // file the new build wrote that must survive. (Directories are
        // created first: SQLite refuses to create files in a missing
        // parent directory, which made the earlier version of this
        // fixture fail with SQLITE_CANTOPEN.)
        {
            use sqlx::sqlite::SqlitePoolOptions;
            fs::create_dir_all(&target).unwrap();
            write_file(&target.join("new-build.txt"), b"keep me");
            let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!(
                    "sqlite://{}?mode=rwc",
                    target.join(app_paths::DB_FILENAME).display()
                ))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT)")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        // The legacy "database" must be a real sqlite file for the row
        // merge to attach it; create it with a proper connection before
        // the adopt call (a fixture that writes plain bytes here fails
        // the attach with SQLITE_NOTADB).
        {
            use sqlx::sqlite::SqlitePoolOptions;
            fs::create_dir_all(&legacy).unwrap();
            let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!(
                    "sqlite://{}?mode=rwc",
                    legacy.join(app_paths::DB_FILENAME).display()
                ))
                .await
                .unwrap();
            for sql in [
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT)",
                "INSERT INTO sessions VALUES ('s1', 'from legacy')",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            pool.close().await;
        }

        adopt_legacy_data_into(Some(&legacy), Some(&target));

        use sqlx::sqlite::SqlitePoolOptions;
        let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!(
                "sqlite://{}?mode=rwc",
                target.join(app_paths::DB_FILENAME).display()
            ))
            .await
            .unwrap();
        let titles: Vec<String> = sqlx::query_scalar("SELECT title FROM sessions")
            .fetch_all(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(titles, vec!["from legacy".to_string()], "rows travel");
        assert_eq!(
            fs::read_to_string(target.join("new-build.txt")).unwrap(),
            "keep me",
            "files the new build wrote survive the merge"
        );
        assert!(
            target.join(MIGRATION_MARKER).is_file(),
            "merge adoption is recorded too"
        );
    }

    /// A target that already holds real conversations is never touched.
    #[tokio::test]
    async fn adopt_leaves_a_used_install_alone() {
        let dir = TempDir::new().unwrap();
        let legacy = make_legacy_dir(dir.path());
        let target = dir.path().join("app.sirius");

        {
            use sqlx::sqlite::SqlitePoolOptions;
            fs::create_dir_all(&target).unwrap();
            let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!(
                    "sqlite://{}?mode=rwc",
                    target.join(app_paths::DB_FILENAME).display()
                ))
                .await
                .unwrap();
            for sql in [
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT)",
                "INSERT INTO sessions VALUES ('mine', 'user data')",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            pool.close().await;
        }

        adopt_legacy_data_into(Some(&legacy), Some(&target));

        use sqlx::sqlite::SqlitePoolOptions;
        let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!(
                "sqlite://{}?mode=rwc",
                target.join(app_paths::DB_FILENAME).display()
            ))
            .await
            .unwrap();
        let titles: Vec<String> = sqlx::query_scalar("SELECT title FROM sessions")
            .fetch_all(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(titles, vec!["user data".to_string()], "user data intact");
        assert!(
            !target.join(MIGRATION_MARKER).exists(),
            "nothing was adopted, so nothing is marked"
        );
        assert!(
            !target.join("files").join("a.txt").exists(),
            "no legacy files leaked in"
        );
    }

    /// Compatible legacy DB (e.g. Cc-kris 0.6.6 or official 0.6.x whose
    /// `_sqlx_migrations` versions and checksums match Sirius's bundled
    /// migrations) still takes the fast whole-directory copy path.
    #[tokio::test]
    async fn adopt_copies_whole_dir_when_migrations_match_bundled() {
        let dir = TempDir::new().unwrap();
        let legacy = make_legacy_dir(dir.path());
        let target = dir.path().join("app.sirius");

        {
            use sqlx::sqlite::SqlitePoolOptions;
            let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!(
                    "sqlite://{}?mode=rwc",
                    legacy.join(app_paths::DB_FILENAME).display()
                ))
                .await
                .unwrap();
            sqlx::query(
                "CREATE TABLE _sqlx_migrations (
                    version BIGINT PRIMARY KEY,
                    description TEXT NOT NULL,
                    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    success BOOLEAN NOT NULL,
                    checksum BLOB NOT NULL,
                    execution_time BIGINT NOT NULL
                )",
            )
            .execute(&pool)
            .await
            .unwrap();
            for m in db_migrations::all().into_iter().filter(|m| m.version <= 42) {
                let checksum = SqlxMigration::new(
                    m.version,
                    Cow::Borrowed(m.description),
                    MigrationType::ReversibleUp,
                    Cow::Borrowed(m.sql),
                    false,
                )
                .checksum
                .into_owned();
                sqlx::query(
                    "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (?, ?, 1, ?, 1)",
                )
                .bind(m.version)
                .bind(m.description)
                .bind(checksum)
                .execute(&pool)
                .await
                .unwrap();
            }
            pool.close().await;
        }

        adopt_legacy_data_into(Some(&legacy), Some(&target));

        assert!(
            target.join(app_paths::DB_FILENAME).is_file(),
            "compatible 0.6.x DB should be copied whole"
        );
        assert!(
            target.join(MIGRATION_MARKER).is_file(),
            "compatible whole-dir copy writes marker"
        );
    }

    /// Diverged legacy DB (official Galley 0.7.x: 043+ checksums diverge,
    /// unknown 052 version, extra columns like `client`/`main_chat`,
    /// `repeat_kind = 'once'`, `auth_kind = 'none'` provider + model, and
    /// 0.7.x-only tables) must skip whole-dir copy pre-open and then
    /// auto-merge cleanly after Sirius runs its own migrations.
    #[tokio::test]
    async fn adopt_defers_diverged_07x_db_and_merges_post_open() {
        let dir = TempDir::new().unwrap();
        let legacy = make_legacy_dir(dir.path());
        let target = dir.path().join("app.sirius");

        // 1. Populate legacy DB with Sirius's real 001..042 schema, then
        //    apply official 0.7.x-style diverged migrations (043..052).
        {
            use sqlx::sqlite::SqlitePoolOptions;
            let pool: sqlx::SqlitePool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!(
                    "sqlite://{}?mode=rwc",
                    legacy.join(app_paths::DB_FILENAME).display()
                ))
                .await
                .unwrap();
            for m in db_migrations::all().into_iter().filter(|m| m.version <= 42) {
                sqlx::raw_sql(m.sql).execute(&pool).await.unwrap();
            }
            sqlx::raw_sql(
                "
                CREATE TABLE _sqlx_migrations (
                    version BIGINT PRIMARY KEY,
                    description TEXT NOT NULL,
                    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    success BOOLEAN NOT NULL,
                    checksum BLOB NOT NULL,
                    execution_time BIGINT NOT NULL
                );
                INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                VALUES (43, 'upstream 043_message_session_client', 1, X'DEADBEEF', 1),
                       (52, 'upstream 052_provider_auth_kind_none', 1, X'CAFEBABE', 1);

                ALTER TABLE sessions ADD COLUMN client TEXT;
                ALTER TABLE sessions ADD COLUMN main_chat INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE messages ADD COLUMN client TEXT;
                CREATE TABLE todos (id TEXT PRIMARY KEY, title TEXT NOT NULL);
                INSERT INTO todos VALUES ('t1', 'upstream only todo');

                -- Widen scheduled_tasks.repeat_kind like upstream 049
                DROP TABLE scheduled_tasks;
                CREATE TABLE scheduled_tasks (
                    id TEXT PRIMARY KEY,
                    project_id TEXT,
                    prompt TEXT NOT NULL,
                    repeat_kind TEXT NOT NULL CHECK (repeat_kind IN ('once','daily','weekly','monthly')),
                    weekdays TEXT,
                    day_of_month INTEGER,
                    time_of_day TEXT NOT NULL,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    last_fired_at TEXT,
                    last_run_session_id TEXT,
                    llm_key TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                -- Widen managed_model_providers.auth_kind like upstream 052
                DROP TABLE managed_models;
                DROP TABLE managed_model_providers;
                CREATE TABLE managed_model_providers (
                    id TEXT PRIMARY KEY,
                    display_name TEXT NOT NULL,
                    protocol TEXT NOT NULL CHECK (protocol IN ('anthropic', 'openai')),
                    api_base TEXT NOT NULL,
                    api_key_ref TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    auth_kind TEXT NOT NULL DEFAULT 'api_key'
                        CHECK (auth_kind IN ('api_key', 'chatgpt_codex_oauth', 'none'))
                );
                CREATE TABLE managed_models (
                    id TEXT PRIMARY KEY,
                    provider_id TEXT NOT NULL REFERENCES managed_model_providers(id) ON DELETE CASCADE,
                    display_name TEXT NOT NULL,
                    model TEXT NOT NULL,
                    advanced_options TEXT NOT NULL DEFAULT '{}',
                    is_default INTEGER NOT NULL DEFAULT 0,
                    last_validated_at TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    preset_options TEXT NOT NULL DEFAULT '{}'
                );

                INSERT INTO sessions (id, title, status, last_activity_at, created_at, updated_at, client, main_chat)
                VALUES ('s1', 'from official 0.7.x', 'idle', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'desktop', 1);
                INSERT INTO messages (id, session_id, turn_index, sequence, role, content, created_at, client)
                VALUES ('m1', 's1', 0, 0, 'user', 'hello from 0.7.x', '2026-01-01T00:00:01Z', 'desktop');

                INSERT INTO scheduled_tasks (id, prompt, repeat_kind, time_of_day, created_at, updated_at)
                VALUES ('st_daily', 'daily brief', 'daily', '09:00', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                       ('st_once', 'one-off reminder', 'once', '10:00', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

                INSERT INTO managed_model_providers (id, display_name, protocol, api_base, api_key_ref, created_at, updated_at, auth_kind)
                VALUES ('p_ollama', 'Ollama Local', 'openai', 'http://localhost:11434/v1', 'ref_ollama', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'none');
                INSERT INTO managed_models (id, provider_id, display_name, model, created_at, updated_at)
                VALUES ('mod_ollama', 'p_ollama', 'Qwen Local', 'qwen2.5', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                ",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }

        // 2. Pre-open startup hook must NOT copy the diverged DB whole or stamp marker.
        adopt_legacy_data_into(Some(&legacy), Some(&target));
        assert!(
            !target.join(app_paths::DB_FILENAME).exists(),
            "diverged 0.7.x DB must not be copied whole before migrations"
        );
        assert!(
            !target.join(MIGRATION_MARKER).exists(),
            "marker must not be written before post-open merge runs"
        );

        // 3. Simulate Sirius opening a fresh DB and running all bundled migrations (001..=047).
        fs::create_dir_all(&target).unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(target.join(app_paths::DB_FILENAME))
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        for m in db_migrations::all() {
            sqlx::raw_sql(m.sql).execute(&pool).await.unwrap();
        }
        let galley = SqliteGalley::from_pool(pool.clone());

        // 4. Post-open hook merges rows + files and writes the adoption marker.
        adopt_legacy_data_into_open_db(Some(&legacy), Some(&target), &galley).await;

        let session_titles: Vec<String> =
            sqlx::query_scalar("SELECT title FROM sessions")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(session_titles, vec!["from official 0.7.x".to_string()]);

        let message_contents: Vec<String> =
            sqlx::query_scalar("SELECT content FROM messages")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(message_contents, vec!["hello from 0.7.x".to_string()]);

        let task_ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM scheduled_tasks")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            task_ids,
            vec!["st_daily".to_string()],
            "compatible daily task travels; 0.7.x-only 'once' task is skipped cleanly"
        );

        let auth_kind: String = sqlx::query_scalar(
            "SELECT auth_kind FROM managed_model_providers WHERE id = 'p_ollama'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(auth_kind, "none", "no-auth provider survives via migration 047");

        let model_name: String = sqlx::query_scalar(
            "SELECT model FROM managed_models WHERE id = 'mod_ollama'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(model_name, "qwen2.5", "model under no-auth provider survives FK check");

        assert_eq!(
            fs::read_to_string(target.join("files").join("a.txt")).unwrap(),
            "attachment"
        );
        assert!(target.join("managed-ga-state").join("memory").join("m.txt").is_file());
        assert!(!target.join("managed-ga-state").join("temp").join("junk.bin").exists());
        assert!(target.join(MIGRATION_MARKER).is_file());

        // 5. Subsequent launch is a no-op once marked.
        write_file(&legacy.join("files").join("later.txt"), b"after");
        adopt_legacy_data_into_open_db(Some(&legacy), Some(&target), &galley).await;
        assert!(!target.join("files").join("later.txt").exists());

        pool.close().await;
    }

    // === Legacy adopt: end-to-end against real production data ===

    /// Paths come from env vars so the test is inert by default and can
    /// never touch the live install. GALLEY_E2E_LEGACY = dir holding a
    /// real 0.6.6 `workbench.db`, GALLEY_E2E_TARGET = the empty "new
    /// install" dir. The assertion is deliberately structural — row
    /// counts are compared by the operator with sqlite3 afterwards.
    #[test]
    fn adopt_e2e_real_legacy_data() {
        let Ok(source) = std::env::var("GALLEY_E2E_LEGACY") else {
            eprintln!("GALLEY_E2E_LEGACY not set — skipping e2e");
            return;
        };
        let Ok(target) = std::env::var("GALLEY_E2E_TARGET") else {
            eprintln!("GALLEY_E2E_TARGET not set — skipping e2e");
            return;
        };
        let source = PathBuf::from(source);
        let target = PathBuf::from(target);
        assert!(source.join(app_paths::DB_FILENAME).is_file());

        adopt_legacy_data_into(Some(&source), Some(&target));

        assert!(
            target.join(app_paths::DB_FILENAME).is_file(),
            "database was copied"
        );
        assert!(target.join(MIGRATION_MARKER).is_file(), "marker stamped");
        let legacy_tables: i64 = std::process::Command::new("sqlite3")
            .arg(target.join(app_paths::DB_FILENAME))
            .arg("SELECT COUNT(*) FROM sessions;")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(-1))
            .unwrap_or(-1);
        let source_tables: i64 = std::process::Command::new("sqlite3")
            .arg(source.join(app_paths::DB_FILENAME))
            .arg("SELECT COUNT(*) FROM sessions;")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(-2))
            .unwrap_or(-2);
        assert_eq!(legacy_tables, source_tables, "session count travelled intact");
    }
}
