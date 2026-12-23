//! xazz-server/src/store.rs — SQLite run-history persistence (issue C1)
//!
//! Each pipeline execution (`POST /execute`) is recorded in a `runs` table so
//! run history survives a server restart and is queryable via the HTTP API.
//!
//!   GET  /runs        → list runs (id, status, rows, code_hash, created_at)
//!   GET  /runs/:id    → single run record (including stored error)
//!   GET  /runs/:id/resources   → persisted resource telemetry (issue #128)
//!   GET  /runs/:id/prediction  → persisted predict diagnostics (issue D3)
//!
//! Storage lives in `xazz.db` in the server's working directory. The DB is
//! opened lazily and the table is created if missing.
//!
//! Multi-tenant (issue C2): every run is tagged with a `tenant`; when a request
//! is authenticated with `X-Xazz-Tenant`, the store only sees/returns that
//! tenant's rows. The `""` tenant is the default (single-tenant / local).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// SQLite database file (relative to the server's working directory).
pub const DB_FILE: &str = "xazz.db";

/// Default cap on retained policy-history rows per tenant (issue C2).
///
/// The table is append-only for audit purposes, but unbounded per-tenant growth
/// is a disk/DoS risk: after each change the oldest rows beyond this cap are
/// dropped. Overridable with `XAZZ_TENANT_POLICY_HISTORY_MAX`.
const DEFAULT_POLICY_HISTORY_MAX: usize = 1000;
/// Environment override for the per-tenant policy-history retention cap.
const POLICY_HISTORY_MAX_ENV: &str = "XAZZ_TENANT_POLICY_HISTORY_MAX";

/// Default cap on retained DP budget window override change rows per tenant
/// (issue C2).
///
/// Kept separate from [`DEFAULT_POLICY_HISTORY_MAX`] so operators can tune the
/// two audit trails independently. Overridable with
/// `XAZZ_TENANT_DP_WINDOW_HISTORY_MAX`.
const DEFAULT_DP_WINDOW_HISTORY_MAX: usize = 1000;
/// Environment override for the per-tenant DP window override change history cap.
const DP_WINDOW_HISTORY_MAX_ENV: &str = "XAZZ_TENANT_DP_WINDOW_HISTORY_MAX";

/// Default cap on retained policy-history retention-window override change rows
/// per tenant (issue C2).
///
/// Kept separate from [`DEFAULT_POLICY_HISTORY_MAX`] so operators can tune the
/// policy-history and its retention-window override audit trails independently.
/// Overridable with `XAZZ_TENANT_POLICY_TTL_HISTORY_MAX`.
const DEFAULT_POLICY_TTL_HISTORY_MAX: usize = 1000;
/// Environment override for the per-tenant policy-history retention-window
/// override change history cap.
const POLICY_TTL_HISTORY_MAX_ENV: &str = "XAZZ_TENANT_POLICY_TTL_HISTORY_MAX";
/// Environment override for the per-tenant policy-history retention window
/// (seconds). Unset or `0` disables time-based expiry, leaving only the count cap.
const POLICY_HISTORY_TTL_ENV: &str = "XAZZ_TENANT_POLICY_HISTORY_TTL_SECS";
/// Default interval between periodic policy-history retention sweeps (seconds).
/// `0` disables the periodic sweep (issue C2).
const DEFAULT_POLICY_HISTORY_SWEEP_SECS: u64 = 3600;
/// Environment override for the periodic policy-history sweep interval.
pub const POLICY_HISTORY_SWEEP_ENV: &str = "XAZZ_POLICY_HISTORY_SWEEP_SECS";

/// Parses the per-tenant policy-history retention cap (issue C2).
///
/// Invalid or `0` values fall back to [`DEFAULT_POLICY_HISTORY_MAX`] so the cap
/// can never be disabled accidentally.
pub fn resolve_policy_history_max(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_POLICY_HISTORY_MAX)
}

/// Parses the per-tenant DP window override change history cap (issue C2).
///
/// Independent from [`resolve_policy_history_max`]; invalid or `0` values fall
/// back to [`DEFAULT_DP_WINDOW_HISTORY_MAX`] so the cap cannot be disabled
/// accidentally.
pub fn resolve_dp_window_history_max(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_DP_WINDOW_HISTORY_MAX)
}

/// Parses the per-tenant policy-history retention-window override change history
/// cap (issue C2).
///
/// Independent from [`resolve_policy_history_max`]; invalid or `0` values fall
/// back to [`DEFAULT_POLICY_TTL_HISTORY_MAX`] so the cap cannot be disabled
/// accidentally.
pub fn resolve_policy_ttl_history_max(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_POLICY_TTL_HISTORY_MAX)
}

/// Parses the per-tenant policy-history retention window in seconds (issue C2).
///
/// `0` (the default) disables time-based expiry. Invalid values also fall back to
/// `0` rather than a shorter window that could silently discard audit rows; the
/// count cap ([`resolve_policy_history_max`]) still bounds growth.
pub fn resolve_policy_history_ttl(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

/// Parses the periodic policy-history sweep interval in seconds (issue C2).
///
/// `0` disables the periodic sweep. Invalid values fall back to
/// [`DEFAULT_POLICY_HISTORY_SWEEP_SECS`] so a typo cannot silently stop cleaning.
pub fn resolve_policy_history_sweep(raw: Option<&str>) -> u64 {
    match raw {
        None => DEFAULT_POLICY_HISTORY_SWEEP_SECS,
        Some(v) => v
            .parse::<u64>()
            .unwrap_or(DEFAULT_POLICY_HISTORY_SWEEP_SECS),
    }
}

/// Current Unix epoch seconds.
fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Creates the run-history and per-tenant DP-budget tables if missing (idempotent).
fn ensure_schema(conn: &Connection) -> Result<(), String> {
    // Multi-instance deployments share one SQLite file: without a busy timeout a
    // concurrent writer fails immediately with SQLITE_BUSY instead of waiting for
    // the other instance's short transaction (issue C2).
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("failed to set sqlite busy timeout: {e}"))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            code_hash TEXT NOT NULL,
            status TEXT NOT NULL,
            rows INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            created_at INTEGER NOT NULL,
            tenant TEXT NOT NULL DEFAULT '',
            resources TEXT,
            prediction TEXT,
            training TEXT
        );
        CREATE TABLE IF NOT EXISTS dp_budget (
            tenant TEXT PRIMARY KEY,
            spent_epsilon REAL NOT NULL DEFAULT 0,
            spent_delta REAL NOT NULL DEFAULT 0,
            window_started_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tenant_policies (
            tenant TEXT PRIMARY KEY,
            policy_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tenant_dp_config (
            tenant TEXT PRIMARY KEY,
            window_secs INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tenant_policy_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant TEXT NOT NULL,
            action TEXT NOT NULL,
            old_policy_json TEXT,
            new_policy_json TEXT,
            changed_by TEXT NOT NULL DEFAULT '',
            changed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS tenant_policy_history_config (
            tenant TEXT PRIMARY KEY,
            ttl_secs INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tenant_policy_history_config_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant TEXT NOT NULL,
            action TEXT NOT NULL,
            old_ttl_secs INTEGER,
            new_ttl_secs INTEGER,
            changed_by TEXT NOT NULL DEFAULT '',
            changed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS tenant_dp_config_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant TEXT NOT NULL,
            action TEXT NOT NULL,
            old_window_secs INTEGER,
            new_window_secs INTEGER,
            changed_by TEXT NOT NULL DEFAULT '',
            changed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS dp_reservation (
            tenant TEXT PRIMARY KEY,
            reservation_id TEXT NOT NULL,
            reserved_epsilon REAL NOT NULL DEFAULT 0,
            reserved_delta REAL NOT NULL DEFAULT 0,
            reserved_at INTEGER NOT NULL DEFAULT 0,
            expires_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS dp_reset_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant TEXT NOT NULL,
            actor TEXT NOT NULL DEFAULT '',
            spent_epsilon_before REAL NOT NULL DEFAULT 0,
            spent_delta_before REAL NOT NULL DEFAULT 0,
            reset_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS dp_stale_settle_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant TEXT NOT NULL,
            reservation_id TEXT NOT NULL,
            epsilon REAL NOT NULL DEFAULT 0,
            delta REAL NOT NULL DEFAULT 0,
            settled_at INTEGER NOT NULL
        );",
    )
    .map_err(|e| format!("failed to create store schema: {e}"))?;
    // Migration for DBs created before the tenant column (issue C2):
    // adding an already-present column is a no-op error we swallow.
    let _ = conn.execute_batch("ALTER TABLE runs ADD COLUMN tenant TEXT NOT NULL DEFAULT ''");
    // Migration for DBs created before budget windows (issue C2):
    let _ = conn.execute_batch(
        "ALTER TABLE dp_budget ADD COLUMN window_started_at INTEGER NOT NULL DEFAULT 0",
    );
    // Migration for DBs created before run resource telemetry (issue #128):
    // adding an already-present column is a no-op error we swallow.
    let _ = conn.execute_batch("ALTER TABLE runs ADD COLUMN resources TEXT");
    // Migration for DBs created before predict diagnostics persistence (issue D3):
    // adding an already-present column is a no-op error we swallow.
    let _ = conn.execute_batch("ALTER TABLE runs ADD COLUMN prediction TEXT");
    // Migration for DBs created before training-report persistence (issue D3):
    // adding an already-present column is a no-op error we swallow.
    let _ = conn.execute_batch("ALTER TABLE runs ADD COLUMN training TEXT");
    Ok(())
}

/// One persisted run record.
#[derive(Debug, Clone, Serialize)]
pub struct RunRecord {
    pub id: i64,
    pub code_hash: String,
    pub status: String,
    pub rows: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Tenant tag (empty string = default/single-tenant) — issue C2
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tenant: String,
    /// Unix epoch seconds
    pub created_at: i64,
}

/// A run's persisted resource telemetry (issue #128).
///
/// `resources_json` is the compact `[xazz:resources]` object captured around the
/// runner subprocess; `None` means the run predates the feature or the platform
/// could not measure it.
#[derive(Debug, Clone, Serialize)]
pub struct RunResourceRecord {
    pub run_id: i64,
    pub tenant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources_json: Option<String>,
}

/// A run's persisted embedding-predict diagnostics (issue D3).
///
/// `prediction_json` is the compact `[xazz:predict]` object captured from the
/// runner; `None` means the run predates the feature or the script did not predict.
#[derive(Debug, Clone, Serialize)]
pub struct RunPredictionRecord {
    pub run_id: i64,
    pub tenant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prediction_json: Option<String>,
}

/// A run's persisted training report (issue D3).
///
/// `training_json` is the compact `[xazz:train]` object captured from the
/// runner; `None` means the run predates the feature or the script did not train.
#[derive(Debug, Clone, Serialize)]
pub struct RunTrainingRecord {
    pub run_id: i64,
    pub tenant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub training_json: Option<String>,
}

/// One append-only policy-pack change record (issue C2).
///
/// `action` is `"set"` (create/replace) or `"delete"`. `old_policy_json` is the
/// pack that was in effect before the change (absent for the first set), and
/// `new_policy_json` is the pack after it (absent for a delete). `changed_by`
/// is the authenticated tenant that performed the self-service change.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyChangeRecord {
    pub id: i64,
    pub tenant: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_policy_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_policy_json: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub changed_by: String,
    /// Unix epoch seconds
    pub changed_at: i64,
}

/// One append-only record of a DP budget reset (issue #124).
///
/// `actor` is who performed the reset: the tenant for a self-service reset, or
/// the administrator identity for a delegated one. `spent_*_before` is the
/// ledger state captured immediately before the reset, so the reset is auditable
/// even though `dp_budget` only keeps the current value.
#[derive(Debug, Clone, Serialize)]
pub struct DpResetRecord {
    pub id: i64,
    pub tenant: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub actor: String,
    pub spent_epsilon_before: f64,
    pub spent_delta_before: f64,
    /// Unix epoch seconds
    pub reset_at: i64,
}

/// One append-only record of a *stale* DP reservation settle (2026-12-04).
///
/// A stale settle is one whose `reservation_id` matched no live reservation — the
/// reservation had already expired and been reclaimed by another instance. The
/// spend is still billed (the ledger must account for every DP release that
/// actually happened), but the settle must not release the new holder's
/// reservation. Recording the stale token here keeps that "billed but not
/// released" event auditable even though `dp_reservation` no longer holds it.
#[derive(Debug, Clone, Serialize)]
pub struct DpStaleSettleRecord {
    pub id: i64,
    pub tenant: String,
    pub reservation_id: String,
    /// The ε billed by the stale settle.
    pub epsilon: f64,
    /// The δ billed by the stale settle.
    pub delta: f64,
    /// Unix epoch seconds
    pub settled_at: i64,
}

/// One append-only record of a per-tenant policy-history retention-window
/// override change (issue C2).
///
/// `action` is `"set"` (create/replace the override) or `"clear"` (remove it,
/// restoring the global default). `old_ttl_secs` is the override in effect before
/// the change (absent for the first set), and `new_ttl_secs` is the override after
/// it (absent for a clear). `changed_by` is the authenticated tenant that
/// performed the self-service change.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyHistoryTtlChangeRecord {
    pub id: i64,
    pub tenant: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub changed_by: String,
    /// Unix epoch seconds
    pub changed_at: i64,
}

/// One append-only record of a per-tenant DP budget window override change
/// (issue C2).
///
/// `action` is `"set"` (create/replace the override) or `"clear"` (remove it,
/// restoring the global default). `old_window_secs` is the override in effect
/// before the change (absent for the first set), and `new_window_secs` is the
/// override after it (absent for a clear). `changed_by` is the authenticated
/// identity that performed the change — the tenant for a self-service change, or
/// the [`Actor`](crate::Actor) for a delegated admin change.
#[derive(Debug, Clone, Serialize)]
pub struct DpWindowChangeRecord {
    pub id: i64,
    pub tenant: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_window_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_window_secs: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub changed_by: String,
    /// Unix epoch seconds
    pub changed_at: i64,
}

/// A reserved slice of a tenant's DP envelope for one in-flight run — issue C2.
///
/// The reservation reserves the tenant's *entire remaining* envelope so that a
/// second server instance cannot hand the same budget to a concurrent run.
/// `id` is an opaque token the holder passes back to
/// [`Store::settle_dp_reservation`]; if the reservation expired and was
/// reclaimed by another instance, the stale token matches nothing and the
/// reclaiming reservation is left intact.
#[derive(Debug, Clone, Serialize)]
pub struct DpReservation {
    pub id: String,
    pub epsilon: f64,
    pub delta: f64,
}

/// Holds the lazily-opened SQLite connection.
pub struct Store {
    conn: Mutex<Option<Connection>>,
    /// Max policy-history rows retained per tenant (issue C2).
    history_max: usize,
    /// Max DP window override change rows retained per tenant (issue C2).
    dp_window_history_max: usize,
    /// Max policy-history retention-window override change rows retained per
    /// tenant (issue C2).
    policy_ttl_history_max: usize,
    /// Global policy-history retention window in seconds (`0` = no time-based
    /// expiry). A stored per-tenant override (`tenant_policy_history_config`)
    /// takes precedence over this default.
    history_ttl_secs: u64,
    /// Completed policy-history sweeps since process start (issue C2
    /// observability). In-memory only — no leader election or DB locking.
    sweep_runs: AtomicU64,
    /// Unix epoch of the last completed sweep (`0` = never).
    sweep_last_epoch: AtomicI64,
    /// Rows removed by the last completed sweep.
    sweep_last_removed: AtomicU64,
}

/// Snapshot of the periodic policy-history sweep's runtime observability
/// (issue C2). Read-only; carries no tenant data.
#[derive(Debug, Clone, Serialize)]
pub struct PolicySweepStats {
    /// Completed sweeps since process start.
    pub runs: u64,
    /// Unix epoch of the last completed sweep (`0` = never).
    pub last_sweep_epoch: i64,
    /// Rows removed by the last completed sweep.
    pub last_removed: u64,
}

impl Store {
    pub fn new() -> Self {
        let history_max =
            resolve_policy_history_max(std::env::var(POLICY_HISTORY_MAX_ENV).ok().as_deref());
        let history_ttl_secs =
            resolve_policy_history_ttl(std::env::var(POLICY_HISTORY_TTL_ENV).ok().as_deref());
        let dp_window_history_max =
            resolve_dp_window_history_max(std::env::var(DP_WINDOW_HISTORY_MAX_ENV).ok().as_deref());
        let policy_ttl_history_max = resolve_policy_ttl_history_max(
            std::env::var(POLICY_TTL_HISTORY_MAX_ENV).ok().as_deref(),
        );
        Store {
            conn: Mutex::new(None),
            history_max,
            dp_window_history_max,
            policy_ttl_history_max,
            history_ttl_secs,
            sweep_runs: AtomicU64::new(0),
            sweep_last_epoch: AtomicI64::new(0),
            sweep_last_removed: AtomicU64::new(0),
        }
    }

    /// Builds a store pinned to an explicit DB path (schema created eagerly).
    /// Used by tests to isolate runs from the real `xazz.db`.
    #[allow(dead_code)]
    pub fn open_at(path: &std::path::Path) -> Self {
        Self::open_at_with_history(path, DEFAULT_POLICY_HISTORY_MAX, 0)
    }

    /// Like [`Store::open_at`] but with an explicit retention cap (tests).
    #[allow(dead_code)]
    fn open_at_with_history_max(path: &std::path::Path, history_max: usize) -> Self {
        Self::open_at_with_history(path, history_max, 0)
    }

    /// Like [`Store::open_at`] but with explicit retention settings (tests).
    fn open_at_with_history(
        path: &std::path::Path,
        history_max: usize,
        history_ttl_secs: u64,
    ) -> Self {
        Self::open_at_with_retention(
            path,
            history_max,
            history_ttl_secs,
            DEFAULT_DP_WINDOW_HISTORY_MAX,
            DEFAULT_POLICY_TTL_HISTORY_MAX,
        )
    }

    /// Opens a store with every retention setting made explicit (tests).
    fn open_at_with_retention(
        path: &std::path::Path,
        history_max: usize,
        history_ttl_secs: u64,
        dp_window_history_max: usize,
        policy_ttl_history_max: usize,
    ) -> Self {
        let conn = Connection::open(path).expect("open store db");
        ensure_schema(&conn).expect("create store schema");
        Store {
            conn: Mutex::new(Some(conn)),
            history_max,
            dp_window_history_max,
            policy_ttl_history_max,
            history_ttl_secs,
            sweep_runs: AtomicU64::new(0),
            sweep_last_epoch: AtomicI64::new(0),
            sweep_last_removed: AtomicU64::new(0),
        }
    }

    /// Opens the DB and creates the schema if needed. Called on first write.
    fn open(&self) -> Result<std::sync::MutexGuard<'_, Option<Connection>>, String> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        if guard.is_none() {
            let conn = Connection::open(PathBuf::from(DB_FILE))
                .map_err(|e| format!("failed to open {}: {e}", DB_FILE))?;
            ensure_schema(&conn)?;
            *guard = Some(conn);
        }
        Ok(guard)
    }

    /// Records a run and returns its id.
    ///
    /// `resources_json` is the run's resource telemetry (issue #128) as a compact
    /// JSON object string, or `None` when the platform/run produced none.
    /// `prediction_json` is the run's embedding-predict diagnostics (issue D3) as a
    /// compact JSON object string, or `None` when the script did not predict.
    /// `training_json` is the run's training report (issue D3) as a compact JSON
    /// object string, or `None` when the script did not train.
    #[allow(clippy::too_many_arguments)]
    pub fn record_run(
        &self,
        code_hash: &str,
        status: &str,
        rows: i64,
        error: Option<&str>,
        tenant: &str,
        resources_json: Option<&str>,
        prediction_json: Option<&str>,
        training_json: Option<&str>,
    ) -> Result<i64, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let created = now_epoch();
        conn.execute(
            "INSERT INTO runs (code_hash, status, rows, error, created_at, tenant, resources, prediction, training) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![code_hash, status, rows, error, created, tenant, resources_json, prediction_json, training_json],
        )
        .map_err(|e| format!("failed to insert run: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    /// Lists runs newest-first, filtered to a tenant.
    pub fn list_runs(&self, limit: usize, tenant: &str) -> Result<Vec<RunRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare("SELECT id, code_hash, status, rows, error, created_at, tenant FROM runs WHERE tenant = ?1 ORDER BY id DESC LIMIT ?2")
            .map_err(|e| format!("failed to prepare list: {e}"))?;
        let rows = stmt
            .query_map(params![tenant, limit as i64], |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    code_hash: row.get(1)?,
                    status: row.get(2)?,
                    rows: row.get(3)?,
                    error: row.get(4)?,
                    created_at: row.get(5)?,
                    tenant: row.get(6)?,
                })
            })
            .map_err(|e| format!("failed to query runs: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("failed to read run row: {e}"))?);
        }
        Ok(out)
    }

    /// Fetches a single run by id, scoped to a tenant.
    pub fn get_run(&self, id: i64, tenant: &str) -> Result<Option<RunRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare("SELECT id, code_hash, status, rows, error, created_at, tenant FROM runs WHERE id = ?1 AND tenant = ?2")
            .map_err(|e| format!("failed to prepare get: {e}"))?;
        let mut rows = stmt
            .query_map(params![id, tenant], |row| {
                Ok(RunRecord {
                    id: row.get(0)?,
                    code_hash: row.get(1)?,
                    status: row.get(2)?,
                    rows: row.get(3)?,
                    error: row.get(4)?,
                    created_at: row.get(5)?,
                    tenant: row.get(6)?,
                })
            })
            .map_err(|e| format!("failed to query run: {e}"))?;
        match rows.next() {
            Some(r) => r.map_err(|e| format!("failed to read run: {e}")).map(Some),
            None => Ok(None),
        }
    }

    /// Fetches a run's persisted resource telemetry (issue #128), scoped to a tenant.
    ///
    /// Returns `Ok(None)` when the run does not exist for the tenant,
    /// `Ok(Some(RunResourceRecord { resources_json: None, .. }))` when the run exists
    /// but no telemetry was recorded (legacy run or no usable counters), and
    /// `Ok(Some(.. resources_json: Some(json)))` when it was.
    pub fn get_run_resources(
        &self,
        id: i64,
        tenant: &str,
    ) -> Result<Option<RunResourceRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare("SELECT id, tenant, resources FROM runs WHERE id = ?1 AND tenant = ?2")
            .map_err(|e| format!("failed to prepare run resources: {e}"))?;
        let mut rows = stmt
            .query_map(params![id, tenant], |row| {
                Ok(RunResourceRecord {
                    run_id: row.get(0)?,
                    tenant: row.get(1)?,
                    resources_json: row.get(2)?,
                })
            })
            .map_err(|e| format!("failed to query run resources: {e}"))?;
        match rows.next() {
            Some(r) => r
                .map_err(|e| format!("failed to read run resources: {e}"))
                .map(Some),
            None => Ok(None),
        }
    }

    /// Fetches a run's persisted predict diagnostics (issue D3), scoped to a tenant.
    ///
    /// Returns `Ok(None)` when the run does not exist for the tenant,
    /// `Ok(Some(RunPredictionRecord { prediction_json: None, .. }))` when the run
    /// exists but no diagnostics were recorded (legacy or non-predicting script),
    /// and `Ok(Some(.. prediction_json: Some(json)))` when they were.
    pub fn get_run_prediction(
        &self,
        id: i64,
        tenant: &str,
    ) -> Result<Option<RunPredictionRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare("SELECT id, tenant, prediction FROM runs WHERE id = ?1 AND tenant = ?2")
            .map_err(|e| format!("failed to prepare run prediction: {e}"))?;
        let mut rows = stmt
            .query_map(params![id, tenant], |row| {
                Ok(RunPredictionRecord {
                    run_id: row.get(0)?,
                    tenant: row.get(1)?,
                    prediction_json: row.get(2)?,
                })
            })
            .map_err(|e| format!("failed to query run prediction: {e}"))?;
        match rows.next() {
            Some(r) => r
                .map_err(|e| format!("failed to read run prediction: {e}"))
                .map(Some),
            None => Ok(None),
        }
    }

    /// Fetches a run's persisted training report (issue D3), scoped to a tenant.
    ///
    /// Returns `Ok(None)` when the run does not exist for the tenant,
    /// `Ok(Some(RunTrainingRecord { training_json: None, .. }))` when the run
    /// exists but no report was recorded (legacy or non-training script),
    /// and `Ok(Some(.. training_json: Some(json)))` when it was.
    pub fn get_run_training(
        &self,
        id: i64,
        tenant: &str,
    ) -> Result<Option<RunTrainingRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare("SELECT id, tenant, training FROM runs WHERE id = ?1 AND tenant = ?2")
            .map_err(|e| format!("failed to prepare run training: {e}"))?;
        let mut rows = stmt
            .query_map(params![id, tenant], |row| {
                Ok(RunTrainingRecord {
                    run_id: row.get(0)?,
                    tenant: row.get(1)?,
                    training_json: row.get(2)?,
                })
            })
            .map_err(|e| format!("failed to query run training: {e}"))?;
        match rows.next() {
            Some(r) => r
                .map_err(|e| format!("failed to read run training: {e}"))
                .map(Some),
            None => Ok(None),
        }
    }

    /// Returns the tenant's cumulative DP spend as `(epsilon, delta)` — issue C2.
    ///
    /// Unknown tenants report `(0.0, 0.0)` (no budget consumed yet). The ledger is
    /// keyed by tenant, so one tenant's spend never affects another's.
    ///
    /// When `window_secs > 0` the budget is a *sliding window*: once the window
    /// anchored at `window_started_at` has elapsed, the spend is reset to zero
    /// (the roll is persisted so later accruals start a fresh window).
    /// `window_secs == 0` keeps the legacy cumulative behavior.
    pub fn dp_spent(&self, tenant: &str, window_secs: u64) -> Result<(f64, f64), String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        roll_dp_window(conn, tenant, window_secs, now_epoch())?;
        conn.query_row(
            "SELECT spent_epsilon, spent_delta FROM dp_budget WHERE tenant = ?1",
            params![tenant],
            |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?)),
        )
        .optional()
        .map(|opt| opt.unwrap_or((0.0, 0.0)))
        .map_err(|e| format!("failed to read dp budget: {e}"))
    }

    /// Returns the tenant's current window anchor (Unix epoch seconds), if a row exists.
    pub fn dp_window_started_at(&self, tenant: &str) -> Result<Option<i64>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        conn.query_row(
            "SELECT window_started_at FROM dp_budget WHERE tenant = ?1",
            params![tenant],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| format!("failed to read dp window: {e}"))
    }

    /// Returns the tenant's live (non-expired) DP reservation, if any — issue #123.
    ///
    /// A reservation holds the tenant's remaining envelope while a run is in
    /// flight. The budget view subtracts it so `remaining_*` reflects what a new
    /// run could actually claim right now. Expired reservations are ignored; they
    /// are reclaimable and no longer hold the budget.
    pub fn live_dp_reservation(
        &self,
        tenant: &str,
    ) -> Result<Option<(DpReservation, i64)>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        conn.query_row(
            "SELECT reservation_id, reserved_epsilon, reserved_delta, expires_at
             FROM dp_reservation WHERE tenant = ?1 AND expires_at > ?2",
            params![tenant, now_epoch()],
            |row| {
                Ok((
                    DpReservation {
                        id: row.get(0)?,
                        epsilon: row.get(1)?,
                        delta: row.get(2)?,
                    },
                    row.get(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("failed to read dp reservation: {e}"))
    }

    /// Adds a run's DP spend to the tenant's cumulative ledger — issue C2.
    ///
    /// The increment is a single atomic UPSERT, so two concurrent runs of the same
    /// tenant cannot lose a spend. Non-positive spends are a no-op. Non-finite
    /// values are rejected so a malformed marker cannot poison the ledger.
    ///
    /// `window_secs` behaves exactly as in [`Store::dp_spent`]: an elapsed window is
    /// rolled (zeroed) before the increment is applied.
    ///
    /// Retained as the direct accrual primitive; `/execute` now bills through
    /// [`Store::settle_dp_reservation`] so the accrual and reservation release are
    /// atomic. Tests use it to seed ledger state.
    #[allow(dead_code)]
    pub fn add_dp_spend(
        &self,
        tenant: &str,
        epsilon: f64,
        delta: f64,
        window_secs: u64,
    ) -> Result<(), String> {
        if !epsilon.is_finite() || !delta.is_finite() {
            return Err("dp spend must be finite".to_string());
        }
        let epsilon = epsilon.max(0.0);
        let delta = delta.max(0.0);
        if epsilon == 0.0 && delta == 0.0 {
            return Ok(());
        }
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let now = now_epoch();
        roll_dp_window(conn, tenant, window_secs, now)?;
        conn.execute(
            "INSERT INTO dp_budget (tenant, spent_epsilon, spent_delta, window_started_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(tenant) DO UPDATE SET
                 spent_epsilon = spent_epsilon + excluded.spent_epsilon,
                 spent_delta   = spent_delta   + excluded.spent_delta,
                 updated_at    = excluded.updated_at",
            params![tenant, epsilon, delta, now],
        )
        .map_err(|e| format!("failed to update dp budget: {e}"))?;
        Ok(())
    }

    /// Atomically reserves a tenant's entire remaining DP envelope for one run — issue C2.
    ///
    /// The in-process per-tenant lock only serializes runs inside one server
    /// process. Across instances the reservation is the cross-process lock: the
    /// reserve is a single SQLite statement that reads the ledger and writes the
    /// reservation together, so exactly one instance can hold a tenant's
    /// reservation at a time. A second instance gets `Ok(None)` and must
    /// fail-closed instead of handing the same budget to another run.
    ///
    /// An elapsed window is rolled before the remaining envelope is computed, and
    /// a reservation whose `ttl_secs` has passed is reclaimed in the same
    /// statement (so an instance that crashed mid-run cannot block the tenant
    /// forever). Only the tenant's own reservation is considered; other tenants
    /// are unaffected.
    ///
    /// Returns `Some(reservation)` with the reserved (remaining) ε/δ, or `None`
    /// when another live reservation already holds the tenant.
    pub fn reserve_dp_budget(
        &self,
        tenant: &str,
        total_epsilon: f64,
        total_delta: f64,
        window_secs: u64,
        ttl_secs: u64,
    ) -> Result<Option<DpReservation>, String> {
        if !total_epsilon.is_finite() || !total_delta.is_finite() {
            return Err("dp envelope must be finite".to_string());
        }
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let now = now_epoch();
        // Roll an elapsed window first so "remaining" is computed against the
        // current window. The reserve statement below is what serializes writers.
        roll_dp_window(conn, tenant, window_secs, now)?;

        let reservation_id = uuid::Uuid::new_v4().to_string();
        let expires_at = now + ttl_secs.max(1) as i64;
        // A single statement: insert the reservation only when no live one exists,
        // computing the remaining envelope from the ledger. If an expired row is
        // present the conflict clause overwrites it (that is the reclaim path).
        let changed = conn
            .execute(
                "INSERT INTO dp_reservation
                     (tenant, reservation_id, reserved_epsilon, reserved_delta, reserved_at, expires_at)
                 SELECT ?1, ?2,
                        MAX(?3 - COALESCE((SELECT spent_epsilon FROM dp_budget WHERE tenant = ?1), 0.0), 0.0),
                        MAX(?4 - COALESCE((SELECT spent_delta   FROM dp_budget WHERE tenant = ?1), 0.0), 0.0),
                        ?5, ?6
                 WHERE NOT EXISTS (
                     SELECT 1 FROM dp_reservation WHERE tenant = ?1 AND expires_at > ?5
                 )
                 ON CONFLICT(tenant) DO UPDATE SET
                     reservation_id   = excluded.reservation_id,
                     reserved_epsilon = excluded.reserved_epsilon,
                     reserved_delta   = excluded.reserved_delta,
                     reserved_at      = excluded.reserved_at,
                     expires_at       = excluded.expires_at
                 WHERE dp_reservation.expires_at <= ?5",
                params![tenant, reservation_id, total_epsilon, total_delta, now, expires_at],
            )
            .map_err(|e| format!("failed to reserve dp budget: {e}"))?;

        if changed == 0 {
            return Ok(None);
        }
        conn.query_row(
            "SELECT reservation_id, reserved_epsilon, reserved_delta
             FROM dp_reservation WHERE tenant = ?1",
            params![tenant],
            |row| {
                Ok(DpReservation {
                    id: row.get(0)?,
                    epsilon: row.get(1)?,
                    delta: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|e| format!("failed to read dp reservation: {e}"))
    }

    /// Releases a reservation and bills the run's *actual* spend in one transaction — issue C2.
    ///
    /// Only the reservation with the matching `reservation_id` is removed, so a
    /// stale settle (its reservation was reclaimed after the TTL expired) cannot
    /// release a newer holder's reservation. `epsilon`/`delta` are the spend the
    /// run actually consumed (0 for a run with no `withDp`), and an elapsed window
    /// is rolled before it is billed. A stale settle is appended to
    /// `dp_stale_settle_history` in the same transaction so the billed-but-not-
    /// released event stays auditable (2026-12-04).
    pub fn settle_dp_reservation(
        &self,
        tenant: &str,
        reservation_id: &str,
        epsilon: f64,
        delta: f64,
        window_secs: u64,
    ) -> Result<(), String> {
        if !epsilon.is_finite() || !delta.is_finite() {
            return Err("dp spend must be finite".to_string());
        }
        let epsilon = epsilon.max(0.0);
        let delta = delta.max(0.0);
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin dp settle transaction: {e}"))?;
        let now = now_epoch();
        roll_dp_window(&tx, tenant, window_secs, now)?;
        if epsilon != 0.0 || delta != 0.0 {
            tx.execute(
                "INSERT INTO dp_budget (tenant, spent_epsilon, spent_delta, window_started_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(tenant) DO UPDATE SET
                     spent_epsilon = spent_epsilon + excluded.spent_epsilon,
                     spent_delta   = spent_delta   + excluded.spent_delta,
                     updated_at    = excluded.updated_at",
                params![tenant, epsilon, delta, now],
            )
            .map_err(|e| format!("failed to update dp budget: {e}"))?;
        }
        let released = tx
            .execute(
                "DELETE FROM dp_reservation WHERE tenant = ?1 AND reservation_id = ?2",
                params![tenant, reservation_id],
            )
            .map_err(|e| format!("failed to release dp reservation: {e}"))?;
        if released == 0 {
            // No live reservation matched the token: it was reclaimed after its TTL
            // expired. The spend above is still billed; record the stale token so
            // the "billed but not released" event is auditable (2026-12-04).
            tx.execute(
                "INSERT INTO dp_stale_settle_history
                     (tenant, reservation_id, epsilon, delta, settled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![tenant, reservation_id, epsilon, delta, now],
            )
            .map_err(|e| format!("failed to record stale dp settle: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit dp settle transaction: {e}"))?;
        Ok(())
    }

    /// Resets a tenant's accumulated DP spend to zero and restarts its window — issue C2.
    ///
    /// Tenant-scoped: other tenants' ledgers are untouched. A zeroed row is kept
    /// (rather than deleted) and re-anchored to now so a fresh window starts immediately.
    ///
    /// Retained as the unaudited primitive; `/dp/budget/reset` records through
    /// [`Store::reset_dp_budget_audited`]. Tests use it to seed reset state.
    #[allow(dead_code)]
    pub fn reset_dp_budget(&self, tenant: &str) -> Result<(), String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let now = now_epoch();
        conn.execute(
            "INSERT INTO dp_budget (tenant, spent_epsilon, spent_delta, window_started_at, updated_at)
             VALUES (?1, 0, 0, ?2, ?2)
             ON CONFLICT(tenant) DO UPDATE SET
                 spent_epsilon     = 0,
                 spent_delta       = 0,
                 window_started_at = ?2,
                 updated_at        = ?2",
            params![tenant, now],
        )
        .map_err(|e| format!("failed to reset dp budget: {e}"))?;
        Ok(())
    }

    /// Resets a tenant's DP spend and records who did it — issue #124.
    ///
    /// The previous spend and the actor are captured in the same transaction as
    /// the reset, so the append-only history cannot drift from the ledger. The
    /// returned record is the row that was written.
    pub fn reset_dp_budget_audited(
        &self,
        tenant: &str,
        actor: &str,
    ) -> Result<DpResetRecord, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin dp reset transaction: {e}"))?;
        let now = now_epoch();
        let (before_epsilon, before_delta) = tx
            .query_row(
                "SELECT spent_epsilon, spent_delta FROM dp_budget WHERE tenant = ?1",
                params![tenant],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?)),
            )
            .optional()
            .map_err(|e| format!("failed to read dp budget: {e}"))?
            .unwrap_or((0.0, 0.0));
        tx.execute(
            "INSERT INTO dp_budget (tenant, spent_epsilon, spent_delta, window_started_at, updated_at)
             VALUES (?1, 0, 0, ?2, ?2)
             ON CONFLICT(tenant) DO UPDATE SET
                 spent_epsilon     = 0,
                 spent_delta       = 0,
                 window_started_at = ?2,
                 updated_at        = ?2",
            params![tenant, now],
        )
        .map_err(|e| format!("failed to reset dp budget: {e}"))?;
        tx.execute(
            "INSERT INTO dp_reset_history
                 (tenant, actor, spent_epsilon_before, spent_delta_before, reset_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![tenant, actor, before_epsilon, before_delta, now],
        )
        .map_err(|e| format!("failed to record dp reset: {e}"))?;
        let id = tx.last_insert_rowid();
        tx.commit()
            .map_err(|e| format!("failed to commit dp reset transaction: {e}"))?;
        Ok(DpResetRecord {
            id,
            tenant: tenant.to_string(),
            actor: actor.to_string(),
            spent_epsilon_before: before_epsilon,
            spent_delta_before: before_delta,
            reset_at: now,
        })
    }

    /// Lists a tenant's DP budget resets newest-first — issue #124.
    ///
    /// `limit`/`offset` page the newest-first list; when `before` is set the page
    /// is selected by id cursor (`id < before`) instead, which avoids the
    /// deep-`OFFSET` scan and stays stable if rows are pruned between pages.
    pub fn list_dp_resets(
        &self,
        tenant: &str,
        limit: usize,
        offset: usize,
        before: Option<i64>,
    ) -> Result<Vec<DpResetRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant, actor, spent_epsilon_before, spent_delta_before, reset_at
                 FROM dp_reset_history WHERE tenant = ?1 AND (?4 IS NULL OR id < ?4)
                 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("failed to prepare dp reset history: {e}"))?;
        let rows = stmt
            .query_map(
                params![tenant, limit as i64, offset as i64, before],
                |row| {
                    Ok(DpResetRecord {
                        id: row.get(0)?,
                        tenant: row.get(1)?,
                        actor: row.get(2)?,
                        spent_epsilon_before: row.get(3)?,
                        spent_delta_before: row.get(4)?,
                        reset_at: row.get(5)?,
                    })
                },
            )
            .map_err(|e| format!("failed to read dp reset history: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to read dp reset history: {e}"))
    }

    /// Lists a tenant's stale DP reservation settles newest-first (2026-12-04).
    ///
    /// Tenant-scoped like the reservations themselves, so one tenant's stale
    /// tokens are never visible to another. The rows are append-only.
    /// `limit`/`offset` page the newest-first list; when `before` is set the page
    /// is selected by id cursor (`id < before`) instead, matching the reset/window
    /// history contract.
    pub fn list_dp_stale_settles(
        &self,
        tenant: &str,
        limit: usize,
        offset: usize,
        before: Option<i64>,
    ) -> Result<Vec<DpStaleSettleRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant, reservation_id, epsilon, delta, settled_at
                 FROM dp_stale_settle_history WHERE tenant = ?1 AND (?4 IS NULL OR id < ?4)
                 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("failed to prepare dp stale settle history: {e}"))?;
        let rows = stmt
            .query_map(
                params![tenant, limit as i64, offset as i64, before],
                |row| {
                    Ok(DpStaleSettleRecord {
                        id: row.get(0)?,
                        tenant: row.get(1)?,
                        reservation_id: row.get(2)?,
                        epsilon: row.get(3)?,
                        delta: row.get(4)?,
                        settled_at: row.get(5)?,
                    })
                },
            )
            .map_err(|e| format!("failed to read dp stale settle history: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to read dp stale settle history: {e}"))
    }

    /// Returns the tenant's stored DP window override in seconds, if any — issue C2.
    ///
    /// `None` means the tenant has no override and the global default applies.
    /// `Some(0)` is an explicit per-tenant "cumulative, no window" setting and must
    /// not be confused with the absence of an override.
    pub fn get_dp_window(&self, tenant: &str) -> Result<Option<u64>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        read_dp_window(conn, tenant)
    }

    /// Stores a tenant's DP window override and appends an append-only change
    /// record — issue C2.
    ///
    /// The window is keyed by tenant, so one tenant's setting never changes
    /// another's. If the tenant already has a budget row, its window anchor is
    /// re-anchored to now so the newly configured window starts at set time
    /// (changing the length cannot retroactively expire spend that was accrued
    /// under the previous setting). The previous override (if any) is captured in
    /// the same transaction, so the audit trail is never out of sync with the
    /// stored override. `changed_by` is the authenticated identity performing the
    /// change (the tenant for a self-service change, the actor for a delegated
    /// admin change).
    pub fn set_dp_window(
        &self,
        tenant: &str,
        window_secs: u64,
        changed_by: &str,
    ) -> Result<(), String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin dp window transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_dp_window(&tx, tenant)?;
        tx.execute(
            "INSERT INTO tenant_dp_config (tenant, window_secs, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(tenant) DO UPDATE SET
                 window_secs = excluded.window_secs,
                 updated_at  = excluded.updated_at",
            params![tenant, window_secs as i64, now],
        )
        .map_err(|e| format!("failed to store tenant dp window: {e}"))?;
        tx.execute(
            "UPDATE dp_budget SET window_started_at = ?1, updated_at = ?1 WHERE tenant = ?2",
            params![now, tenant],
        )
        .map_err(|e| format!("failed to re-anchor dp window: {e}"))?;
        insert_dp_window_change(
            &tx,
            tenant,
            "set",
            previous,
            Some(window_secs),
            changed_by,
            now,
        )?;
        prune_dp_window_history(&tx, tenant, self.dp_window_history_max)?;
        tx.commit()
            .map_err(|e| format!("failed to commit dp window transaction: {e}"))?;
        Ok(())
    }

    /// Removes a tenant's DP window override and appends an append-only change
    /// record. Returns `true` if one existed — issue C2.
    ///
    /// After removal the tenant falls back to the global `XAZZ_TENANT_DP_WINDOW_SECS`
    /// default. Other tenants' overrides are untouched. The removal and its change
    /// record commit together; a clear that removes nothing records nothing.
    /// `changed_by` is the authenticated identity performing the change.
    pub fn clear_dp_window(&self, tenant: &str, changed_by: &str) -> Result<bool, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin dp window transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_dp_window(&tx, tenant)?;
        let deleted = tx
            .execute(
                "DELETE FROM tenant_dp_config WHERE tenant = ?1",
                params![tenant],
            )
            .map_err(|e| format!("failed to clear tenant dp window: {e}"))?;
        if deleted > 0 {
            insert_dp_window_change(&tx, tenant, "clear", previous, None, changed_by, now)?;
            prune_dp_window_history(&tx, tenant, self.dp_window_history_max)?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit dp window transaction: {e}"))?;
        Ok(deleted > 0)
    }

    /// Lists a tenant's DP budget window override change history, newest-first —
    /// issue C2.
    ///
    /// History is tenant-scoped like the overrides themselves, so one tenant's
    /// change trail is never visible to another. The rows are append-only up to
    /// the retention cap and survive override replacement/removal.
    /// `limit`/`offset` page the newest-first list; when `before` is set the page
    /// is selected by id cursor (`id < before`) instead, which avoids the
    /// deep-`OFFSET` scan and stays stable if rows are pruned between pages.
    pub fn list_dp_window_history(
        &self,
        tenant: &str,
        limit: usize,
        offset: usize,
        before: Option<i64>,
    ) -> Result<Vec<DpWindowChangeRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant, action, old_window_secs, new_window_secs, changed_by, changed_at
                 FROM tenant_dp_config_history
                 WHERE tenant = ?1 AND (?4 IS NULL OR id < ?4)
                 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("failed to prepare dp window history: {e}"))?;
        let rows = stmt
            .query_map(
                params![tenant, limit as i64, offset as i64, before],
                |row| {
                    Ok(DpWindowChangeRecord {
                        id: row.get(0)?,
                        tenant: row.get(1)?,
                        action: row.get(2)?,
                        old_window_secs: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                        new_window_secs: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                        changed_by: row.get(5)?,
                        changed_at: row.get(6)?,
                    })
                },
            )
            .map_err(|e| format!("failed to query dp window history: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("failed to read dp window history row: {e}"))?);
        }
        Ok(out)
    }

    /// The global policy-history retention window resolved at construction — issue C2.
    ///
    /// This is the fallback for tenants without a stored override.
    pub fn policy_history_ttl_default(&self) -> u64 {
        self.history_ttl_secs
    }

    /// Returns the tenant's stored policy-history retention-window override in
    /// seconds, if any — issue C2.
    ///
    /// `None` means the tenant has no override and the global default applies.
    /// `Some(0)` is an explicit per-tenant "no time-based expiry" setting and must
    /// not be confused with the absence of an override.
    pub fn get_policy_history_ttl(&self, tenant: &str) -> Result<Option<u64>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        read_policy_history_ttl(conn, tenant)
    }

    /// Stores a tenant's policy-history retention-window override and appends an
    /// append-only change record — issue C2.
    ///
    /// The window is keyed by tenant, so one tenant's setting never changes
    /// another's. The previous override (if any) is captured in the same
    /// transaction, so the audit trail is never out of sync with the stored
    /// override. `changed_by` is the authenticated tenant performing the
    /// self-service change.
    pub fn set_policy_history_ttl(
        &self,
        tenant: &str,
        ttl_secs: u64,
        changed_by: &str,
    ) -> Result<(), String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin policy history ttl transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_policy_history_ttl(&tx, tenant)?;
        tx.execute(
            "INSERT INTO tenant_policy_history_config (tenant, ttl_secs, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(tenant) DO UPDATE SET
                 ttl_secs   = excluded.ttl_secs,
                 updated_at = excluded.updated_at",
            params![tenant, ttl_secs as i64, now],
        )
        .map_err(|e| format!("failed to store tenant policy history ttl: {e}"))?;
        insert_policy_history_ttl_change(
            &tx,
            tenant,
            "set",
            previous,
            Some(ttl_secs),
            changed_by,
            now,
        )?;
        prune_policy_history_ttl_history(&tx, tenant, self.policy_ttl_history_max)?;
        tx.commit()
            .map_err(|e| format!("failed to commit policy history ttl transaction: {e}"))?;
        Ok(())
    }

    /// Removes a tenant's policy-history retention-window override and appends an
    /// append-only change record. Returns `true` if one existed — issue C2.
    ///
    /// After removal the tenant falls back to the global
    /// `XAZZ_TENANT_POLICY_HISTORY_TTL_SECS` default. Other tenants' overrides are
    /// untouched. The removal and its change record commit together; a clear that
    /// removes nothing records nothing.
    pub fn clear_policy_history_ttl(&self, tenant: &str, changed_by: &str) -> Result<bool, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin policy history ttl transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_policy_history_ttl(&tx, tenant)?;
        let deleted = tx
            .execute(
                "DELETE FROM tenant_policy_history_config WHERE tenant = ?1",
                params![tenant],
            )
            .map_err(|e| format!("failed to clear tenant policy history ttl: {e}"))?;
        if deleted > 0 {
            insert_policy_history_ttl_change(
                &tx, tenant, "clear", previous, None, changed_by, now,
            )?;
            prune_policy_history_ttl_history(&tx, tenant, self.policy_ttl_history_max)?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit policy history ttl transaction: {e}"))?;
        Ok(deleted > 0)
    }

    /// Lists a tenant's policy-history retention-window override change history,
    /// newest-first — issue C2.
    ///
    /// History is tenant-scoped like the overrides themselves, so one tenant's
    /// change trail is never visible to another. The rows are append-only up to
    /// the retention cap (see [`resolve_policy_ttl_history_max`]) and survive
    /// override replacement/removal. `limit`/`offset` page the newest-first list;
    /// when `before` is set the page is selected by id cursor (`id < before`)
    /// instead, which avoids the deep-`OFFSET` scan and stays stable if rows are
    /// pruned between pages.
    pub fn list_policy_history_ttl_history(
        &self,
        tenant: &str,
        limit: usize,
        offset: usize,
        before: Option<i64>,
    ) -> Result<Vec<PolicyHistoryTtlChangeRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant, action, old_ttl_secs, new_ttl_secs, changed_by, changed_at
                 FROM tenant_policy_history_config_history
                 WHERE tenant = ?1 AND (?4 IS NULL OR id < ?4)
                 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("failed to prepare policy history ttl history: {e}"))?;
        let rows = stmt
            .query_map(
                params![tenant, limit as i64, offset as i64, before],
                |row| {
                    Ok(PolicyHistoryTtlChangeRecord {
                        id: row.get(0)?,
                        tenant: row.get(1)?,
                        action: row.get(2)?,
                        old_ttl_secs: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                        new_ttl_secs: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                        changed_by: row.get(5)?,
                        changed_at: row.get(6)?,
                    })
                },
            )
            .map_err(|e| format!("failed to query policy history ttl history: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("failed to read policy history ttl history row: {e}"))?);
        }
        Ok(out)
    }

    /// Returns the tenant's stored policy pack JSON, if any — issue C2.
    ///
    /// The pack is keyed by tenant, so one tenant's policy pack is never applied to
    /// another. The caller is responsible for parsing/validating it (fail-closed).
    pub fn get_tenant_policy(&self, tenant: &str) -> Result<Option<String>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        conn.query_row(
            "SELECT policy_json FROM tenant_policies WHERE tenant = ?1",
            params![tenant],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("failed to read tenant policy: {e}"))
    }

    /// Stores (or replaces) a tenant's policy pack JSON and appends an
    /// append-only change record — issue C2.
    ///
    /// Validation happens before the write (the caller parses with
    /// `Policy::from_json_str`), so a stored pack is always well-formed.
    /// `changed_by` is the authenticated tenant performing the self-service
    /// change; the previous pack (if any) is captured in the same transaction so
    /// the audit trail is never out of sync with the stored pack.
    pub fn set_tenant_policy(
        &self,
        tenant: &str,
        policy_json: &str,
        changed_by: &str,
    ) -> Result<(), String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin policy transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_policy_json(&tx, tenant)?;
        tx.execute(
            "INSERT INTO tenant_policies (tenant, policy_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(tenant) DO UPDATE SET
                 policy_json = excluded.policy_json,
                 updated_at  = excluded.updated_at",
            params![tenant, policy_json, now],
        )
        .map_err(|e| format!("failed to store tenant policy: {e}"))?;
        insert_policy_change(
            &tx,
            tenant,
            "set",
            previous.as_deref(),
            Some(policy_json),
            changed_by,
            now,
        )?;
        prune_policy_history(
            &tx,
            tenant,
            self.history_max,
            effective_history_ttl(&tx, tenant, self.history_ttl_secs)?,
            now,
        )?;
        tx.commit()
            .map_err(|e| format!("failed to commit policy transaction: {e}"))?;
        Ok(())
    }

    /// Deletes a tenant's stored policy pack. Returns `true` if one existed — issue C2.
    ///
    /// The removal and its append-only change record (`action = "delete"`) commit
    /// together; the captured `old_policy_json` preserves what was in effect.
    pub fn delete_tenant_policy(&self, tenant: &str, changed_by: &str) -> Result<bool, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin policy transaction: {e}"))?;
        let now = now_epoch();
        let previous = read_policy_json(&tx, tenant)?;
        let deleted = tx
            .execute(
                "DELETE FROM tenant_policies WHERE tenant = ?1",
                params![tenant],
            )
            .map_err(|e| format!("failed to delete tenant policy: {e}"))?;
        if deleted > 0 {
            insert_policy_change(
                &tx,
                tenant,
                "delete",
                previous.as_deref(),
                None,
                changed_by,
                now,
            )?;
            prune_policy_history(
                &tx,
                tenant,
                self.history_max,
                effective_history_ttl(&tx, tenant, self.history_ttl_secs)?,
                now,
            )?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit policy transaction: {e}"))?;
        Ok(deleted > 0)
    }

    /// Lists a tenant's policy-pack change history, newest-first — issue C2.
    ///
    /// History is tenant-scoped like the packs themselves, so one tenant's change
    /// trail is never visible to another. The rows are append-only up to the
    /// retention cap (see [`resolve_policy_history_max`]) and retention window —
    /// the tenant's stored override when present, else the global
    /// (see [`resolve_policy_history_ttl`]) — and survive pack
    /// replacement/deletion. `limit`/`offset` page the newest-first list; rows
    /// older than the retention window are filtered out even if a write has not
    /// pruned them yet. When `before` is set the page is selected by id cursor
    /// (`id < before`) instead, which avoids the deep-`OFFSET` scan and stays
    /// stable when pruning removes older rows between pages.
    pub fn list_policy_history(
        &self,
        tenant: &str,
        limit: usize,
        offset: usize,
        before: Option<i64>,
    ) -> Result<Vec<PolicyChangeRecord>, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let ttl = effective_history_ttl(conn, tenant, self.history_ttl_secs)?;
        let cutoff = history_cutoff(ttl, now_epoch());
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant, action, old_policy_json, new_policy_json, changed_by, changed_at
                 FROM tenant_policy_history
                 WHERE tenant = ?1 AND changed_at >= ?2 AND (?5 IS NULL OR id < ?5)
                 ORDER BY id DESC LIMIT ?3 OFFSET ?4",
            )
            .map_err(|e| format!("failed to prepare policy history: {e}"))?;
        let rows = stmt
            .query_map(
                params![tenant, cutoff, limit as i64, offset as i64, before],
                |row| {
                    Ok(PolicyChangeRecord {
                        id: row.get(0)?,
                        tenant: row.get(1)?,
                        action: row.get(2)?,
                        old_policy_json: row.get(3)?,
                        new_policy_json: row.get(4)?,
                        changed_by: row.get(5)?,
                        changed_at: row.get(6)?,
                    })
                },
            )
            .map_err(|e| format!("failed to query policy history: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("failed to read policy history row: {e}"))?);
        }
        Ok(out)
    }

    /// Physically trims policy-history rows for every tenant — periodic sweep
    /// (issue C2).
    ///
    /// Pruning normally runs inside a pack/override change, so an idle tenant
    /// whose retention window elapsed (or whose count cap was lowered) keeps
    /// stale rows on disk (hidden only by the read filter). This sweep enforces
    /// both retentions without waiting for a write: it removes rows older than the
    /// tenant's effective window (stored override first, else the global default,
    /// so an explicit `0` override is never expired) and trims the policy history
    /// to the pack cap ([`resolve_policy_history_max`]), the retention-window
    /// override change history to its own cap ([`resolve_policy_ttl_history_max`]),
    /// and the DP-window override change history to its own cap
    /// ([`resolve_dp_window_history_max`]). The override change histories only
    /// ever get the count cap — their own windows must not expire the audit trail
    /// of who set them. Tenants are discovered from all three tables so an
    /// override-only tenant is still trimmed. Returns the number of rows removed.
    pub fn sweep_expired_policy_history(&self) -> Result<usize, String> {
        let guard = self.open()?;
        let conn = guard.as_ref().expect("open guarantees Some");
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin policy sweep transaction: {e}"))?;
        let now = now_epoch();
        let tenants = {
            let mut stmt = tx
                .prepare(
                    "SELECT tenant FROM tenant_policy_history
                     UNION
                     SELECT tenant FROM tenant_policy_history_config_history
                     UNION
                     SELECT tenant FROM tenant_dp_config_history",
                )
                .map_err(|e| format!("failed to list policy-history tenants: {e}"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| format!("failed to query policy-history tenants: {e}"))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| format!("failed to read policy-history tenant: {e}"))?);
            }
            out
        };
        let mut removed = 0usize;
        for tenant in tenants {
            let ttl = effective_history_ttl(&tx, &tenant, self.history_ttl_secs)?;
            removed += prune_policy_history(&tx, &tenant, self.history_max, ttl, now)?;
            removed += prune_policy_history_ttl_history(&tx, &tenant, self.policy_ttl_history_max)?;
            removed += prune_dp_window_history(&tx, &tenant, self.dp_window_history_max)?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit policy sweep: {e}"))?;
        // Observability (issue C2): record the completed sweep. In-memory only —
        // no coordination is added for multi-instance deployments.
        self.sweep_runs.fetch_add(1, Ordering::Relaxed);
        self.sweep_last_epoch.store(now_epoch(), Ordering::Relaxed);
        self.sweep_last_removed
            .store(removed as u64, Ordering::Relaxed);
        Ok(removed)
    }

    /// Snapshot of the periodic policy-history sweep's runtime observability
    /// (issue C2): completed run count, last completion time, and rows removed by
    /// the last run. Read-only and tenant-independent.
    pub fn policy_sweep_stats(&self) -> PolicySweepStats {
        PolicySweepStats {
            runs: self.sweep_runs.load(Ordering::Relaxed),
            last_sweep_epoch: self.sweep_last_epoch.load(Ordering::Relaxed),
            last_removed: self.sweep_last_removed.load(Ordering::Relaxed),
        }
    }
}

/// Oldest `changed_at` still retained under a retention window (`0` = no limit).
///
/// Uses `0` as the "no limit" cutoff: `changed_at` is always a positive Unix
/// epoch, so `changed_at >= 0` keeps every row.
fn history_cutoff(ttl_secs: u64, now: i64) -> i64 {
    if ttl_secs > 0 {
        now - ttl_secs as i64
    } else {
        0
    }
}

/// Reads a tenant's stored policy-history retention-window override, if any.
fn read_policy_history_ttl(conn: &Connection, tenant: &str) -> Result<Option<u64>, String> {
    conn.query_row(
        "SELECT ttl_secs FROM tenant_policy_history_config WHERE tenant = ?1",
        params![tenant],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|opt| opt.map(|secs| secs.max(0) as u64))
    .map_err(|e| format!("failed to read tenant policy history ttl: {e}"))
}

/// Reads a tenant's stored DP budget window override, if any.
fn read_dp_window(conn: &Connection, tenant: &str) -> Result<Option<u64>, String> {
    conn.query_row(
        "SELECT window_secs FROM tenant_dp_config WHERE tenant = ?1",
        params![tenant],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|opt| opt.map(|secs| secs.max(0) as u64))
    .map_err(|e| format!("failed to read tenant dp window: {e}"))
}

/// Resolves a tenant's effective policy-history retention window.
///
/// A stored per-tenant override takes precedence over the global `default_ttl`.
/// Called with the connection bound to the surrounding write transaction so the
/// retained rows and the change that triggers pruning stay consistent.
fn effective_history_ttl(conn: &Connection, tenant: &str, default_ttl: u64) -> Result<u64, String> {
    Ok(read_policy_history_ttl(conn, tenant)?.unwrap_or(default_ttl))
}

/// Reads a tenant's stored pack within a transaction, if present.
fn read_policy_json(conn: &Connection, tenant: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT policy_json FROM tenant_policies WHERE tenant = ?1",
        params![tenant],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| format!("failed to read tenant policy: {e}"))
}

/// Appends one policy-pack change row (never updates/deletes).
fn insert_policy_change(
    conn: &Connection,
    tenant: &str,
    action: &str,
    old_policy_json: Option<&str>,
    new_policy_json: Option<&str>,
    changed_by: &str,
    changed_at: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO tenant_policy_history
             (tenant, action, old_policy_json, new_policy_json, changed_by, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            tenant,
            action,
            old_policy_json,
            new_policy_json,
            changed_by,
            changed_at
        ],
    )
    .map_err(|e| format!("failed to record policy change: {e}"))?;
    Ok(())
}

/// Trims a tenant's policy history to its retention cap and window (issue C2).
///
/// Runs in the same transaction as the change that triggered it, so the table
/// never grows unbounded while the newest rows (the ones the audit endpoint
/// serves) are always preserved. Rows older than the retention window are
/// removed first; the count cap then keeps at most `max` rows. Other tenants are
/// never touched. Returns the number of rows removed.
fn prune_policy_history(
    conn: &Connection,
    tenant: &str,
    max: usize,
    ttl_secs: u64,
    now: i64,
) -> Result<usize, String> {
    let mut removed = 0usize;
    if ttl_secs > 0 {
        removed += conn
            .execute(
                "DELETE FROM tenant_policy_history WHERE tenant = ?1 AND changed_at < ?2",
                params![tenant, history_cutoff(ttl_secs, now)],
            )
            .map_err(|e| format!("failed to expire policy history: {e}"))?;
    }
    if max == 0 {
        return Ok(removed);
    }
    removed += conn
        .execute(
            "DELETE FROM tenant_policy_history
         WHERE tenant = ?1
           AND id NOT IN (
               SELECT id FROM tenant_policy_history
               WHERE tenant = ?1 ORDER BY id DESC LIMIT ?2
           )",
            params![tenant, max as i64],
        )
        .map_err(|e| format!("failed to prune policy history: {e}"))?;
    Ok(removed)
}

/// Appends one policy-history retention-window override change row (never
/// updates/deletes) — issue C2.
fn insert_policy_history_ttl_change(
    conn: &Connection,
    tenant: &str,
    action: &str,
    old_ttl_secs: Option<u64>,
    new_ttl_secs: Option<u64>,
    changed_by: &str,
    changed_at: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO tenant_policy_history_config_history
             (tenant, action, old_ttl_secs, new_ttl_secs, changed_by, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            tenant,
            action,
            old_ttl_secs.map(|v| v as i64),
            new_ttl_secs.map(|v| v as i64),
            changed_by,
            changed_at
        ],
    )
    .map_err(|e| format!("failed to record policy history ttl change: {e}"))?;
    Ok(())
}

/// Trims a tenant's policy-history retention-window override change history to its
/// count cap (issue C2).
///
/// Runs in the same transaction as the change that triggered it, so the table
/// never grows unbounded while the newest rows (the ones the audit endpoint
/// serves) are preserved. Only the count cap applies — the override's own window
/// must not expire the audit trail of who set it. Other tenants are never touched.
/// Returns the number of rows removed.
fn prune_policy_history_ttl_history(
    conn: &Connection,
    tenant: &str,
    max: usize,
) -> Result<usize, String> {
    if max == 0 {
        return Ok(0);
    }
    let removed = conn
        .execute(
            "DELETE FROM tenant_policy_history_config_history
         WHERE tenant = ?1
           AND id NOT IN (
               SELECT id FROM tenant_policy_history_config_history
               WHERE tenant = ?1 ORDER BY id DESC LIMIT ?2
           )",
            params![tenant, max as i64],
        )
        .map_err(|e| format!("failed to prune policy history ttl history: {e}"))?;
    Ok(removed)
}

/// Appends one DP budget window override change row (never updates/deletes) —
/// issue C2.
fn insert_dp_window_change(
    conn: &Connection,
    tenant: &str,
    action: &str,
    old_window_secs: Option<u64>,
    new_window_secs: Option<u64>,
    changed_by: &str,
    changed_at: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO tenant_dp_config_history
             (tenant, action, old_window_secs, new_window_secs, changed_by, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            tenant,
            action,
            old_window_secs.map(|v| v as i64),
            new_window_secs.map(|v| v as i64),
            changed_by,
            changed_at
        ],
    )
    .map_err(|e| format!("failed to record dp window change: {e}"))?;
    Ok(())
}

/// Trims a tenant's DP budget window override change history to its count cap —
/// issue C2.
///
/// Runs in the same transaction as the change that triggered it, so the table
/// never grows unbounded while the newest rows (the ones the audit endpoint
/// serves) are preserved. Only the count cap applies — the override's own window
/// must not expire the audit trail of who set it. Other tenants are never
/// touched. Returns the number of rows removed.
fn prune_dp_window_history(conn: &Connection, tenant: &str, max: usize) -> Result<usize, String> {
    if max == 0 {
        return Ok(0);
    }
    let removed = conn
        .execute(
            "DELETE FROM tenant_dp_config_history
         WHERE tenant = ?1
           AND id NOT IN (
               SELECT id FROM tenant_dp_config_history
               WHERE tenant = ?1 ORDER BY id DESC LIMIT ?2
           )",
            params![tenant, max as i64],
        )
        .map_err(|e| format!("failed to prune dp window history: {e}"))?;
    Ok(removed)
}

impl Default for Store {
    fn default() -> Self {
        Store::new()
    }
}

/// Rolls a tenant's budget window when it has elapsed (no-op when disabled).
///
/// A row with `window_started_at = 0` is treated as "window not yet anchored" and
/// is re-anchored to `now`. The roll zeroes both ε and δ.
fn roll_dp_window(
    conn: &Connection,
    tenant: &str,
    window_secs: u64,
    now: i64,
) -> Result<(), String> {
    if window_secs == 0 {
        return Ok(());
    }
    conn.execute(
        "UPDATE dp_budget
         SET spent_epsilon = 0,
             spent_delta = 0,
             window_started_at = ?1,
             updated_at = ?1
         WHERE tenant = ?2
           AND (window_started_at = 0 OR ?1 - window_started_at >= ?3)",
        params![now, tenant, window_secs as i64],
    )
    .map_err(|e| format!("failed to roll dp window: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_lists_runs() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        let id = store
            .record_run("hash1", "success", 42, None, "tenant-a", None, None, None)
            .expect("insert");
        let id2 = store
            .record_run(
                "hash2",
                "failed",
                0,
                Some("boom"),
                "tenant-a",
                None,
                None,
                None,
            )
            .expect("insert");
        // A different tenant's run must not be visible to tenant-a.
        let id_other = store
            .record_run("hash3", "success", 1, None, "tenant-b", None, None, None)
            .expect("insert");

        let list = store.list_runs(10, "tenant-a").expect("list");
        assert_eq!(list.len(), 2, "{list:?}");
        assert!(list.iter().all(|r| r.tenant == "tenant-a"));
        let first = &list[0];
        assert!(first.id == id2 || first.id == id);
        // Newest first.
        assert_eq!(first.id.max(id2), first.id);

        let got = store.get_run(id, "tenant-a").expect("get").expect("exists");
        assert_eq!(got.status, "success");
        assert_eq!(got.rows, 42);
        assert!(got.error.is_none());

        let got2 = store
            .get_run(id2, "tenant-a")
            .expect("get")
            .expect("exists");
        assert_eq!(got2.status, "failed");
        assert_eq!(got2.error.as_deref(), Some("boom"));

        // Cross-tenant access is denied: tenant-a cannot read tenant-b's run.
        assert!(
            store
                .get_run(id_other, "tenant-a")
                .expect("no err")
                .is_none()
        );
        // tenant-b sees only its own run.
        let b_list = store.list_runs(10, "tenant-b").expect("list");
        assert_eq!(b_list.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_run_returns_none() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_miss_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);
        assert!(store.get_run(999_999, "").expect("no err").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Resource telemetry is stored per run and scoped to its tenant (issue #128).
    #[test]
    fn run_resources_are_persisted_and_tenant_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_res_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        let json = r#"{"duration_ms":12,"cpu_user_ms":3,"source":"runner-process-tree"}"#;
        let id = store
            .record_run(
                "hash",
                "success",
                1,
                None,
                "tenant-a",
                Some(json),
                None,
                None,
            )
            .expect("insert");
        let legacy = store
            .record_run("hash2", "success", 1, None, "tenant-a", None, None, None)
            .expect("insert");

        let rec = store
            .get_run_resources(id, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert_eq!(rec.run_id, id);
        assert_eq!(rec.resources_json.as_deref(), Some(json));

        // A run without telemetry still resolves, but with no payload.
        let none = store
            .get_run_resources(legacy, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert!(none.resources_json.is_none());

        // Cross-tenant access and unknown ids are not found.
        assert!(
            store
                .get_run_resources(id, "tenant-b")
                .expect("no err")
                .is_none()
        );
        assert!(
            store
                .get_run_resources(999_999, "tenant-a")
                .expect("no err")
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Predict diagnostics are stored per run and scoped to its tenant (issue D3).
    #[test]
    fn run_prediction_is_persisted_and_tenant_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_pred_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        let json = r#"{"model_name":"AirPredictor","report":{"embedding_out_of_range":3}}"#;
        let id = store
            .record_run(
                "hash",
                "success",
                1,
                None,
                "tenant-a",
                None,
                Some(json),
                None,
            )
            .expect("insert");
        let legacy = store
            .record_run("hash2", "success", 1, None, "tenant-a", None, None, None)
            .expect("insert");

        let rec = store
            .get_run_prediction(id, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert_eq!(rec.run_id, id);
        assert_eq!(rec.prediction_json.as_deref(), Some(json));

        // A run without diagnostics still resolves, but with no payload.
        let none = store
            .get_run_prediction(legacy, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert!(none.prediction_json.is_none());

        // Cross-tenant access and unknown ids are not found.
        assert!(
            store
                .get_run_prediction(id, "tenant-b")
                .expect("no err")
                .is_none()
        );
        assert!(
            store
                .get_run_prediction(999_999, "tenant-a")
                .expect("no err")
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Training reports are stored per run and scoped to its tenant (issue D3).
    #[test]
    fn run_training_is_persisted_and_tenant_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_train_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        let json = r#"{"model_name":"AirPredictor","report":{"final_r2":0.707}}"#;
        let id = store
            .record_run(
                "hash",
                "success",
                1,
                None,
                "tenant-a",
                None,
                None,
                Some(json),
            )
            .expect("insert");
        let legacy = store
            .record_run("hash2", "success", 1, None, "tenant-a", None, None, None)
            .expect("insert");

        let rec = store
            .get_run_training(id, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert_eq!(rec.run_id, id);
        assert_eq!(rec.training_json.as_deref(), Some(json));

        // A run without a report still resolves, but with no payload.
        let none = store
            .get_run_training(legacy, "tenant-a")
            .expect("no err")
            .expect("exists");
        assert!(none.training_json.is_none());

        // Cross-tenant access and unknown ids are not found.
        assert!(
            store
                .get_run_training(id, "tenant-b")
                .expect("no err")
                .is_none()
        );
        assert!(
            store
                .get_run_training(999_999, "tenant-a")
                .expect("no err")
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DP budget accrues cumulatively and is isolated per tenant (issue C2).
    #[test]
    fn dp_budget_accrues_and_is_tenant_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_dp_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        // Unknown tenant starts at zero.
        assert_eq!(store.dp_spent("a", 0).expect("read"), (0.0, 0.0));

        store.add_dp_spend("a", 1.5, 0.0, 0).expect("spend 1");
        store.add_dp_spend("a", 0.5, 1e-5, 0).expect("spend 2");
        let (eps, delta) = store.dp_spent("a", 0).expect("read");
        assert!((eps - 2.0).abs() < 1e-12, "eps={eps}");
        assert!((delta - 1e-5).abs() < 1e-15, "delta={delta}");

        // Tenant isolation: b is untouched by a's spend.
        assert_eq!(store.dp_spent("b", 0).expect("read"), (0.0, 0.0));

        // A zero-spend update is a no-op; non-finite values are rejected.
        store.add_dp_spend("a", 0.0, 0.0, 0).expect("no-op");
        assert!((store.dp_spent("a", 0).expect("read").0 - 2.0).abs() < 1e-12);
        assert!(store.add_dp_spend("a", f64::NAN, 0.0, 0).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tenant can reset its accumulated spend; the reset is tenant-scoped (issue C2).
    #[test]
    fn dp_budget_reset_is_tenant_scoped() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_reset_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        store.add_dp_spend("a", 3.0, 1e-5, 0).expect("spend a");
        store.add_dp_spend("b", 1.0, 0.0, 0).expect("spend b");

        store.reset_dp_budget("a").expect("reset a");
        assert_eq!(store.dp_spent("a", 0).expect("read a"), (0.0, 0.0));
        // b is unaffected.
        assert!((store.dp_spent("b", 0).expect("read b").0 - 1.0).abs() < 1e-12);

        // Reset also re-anchors the window.
        assert!(
            store
                .dp_window_started_at("a")
                .expect("anchor")
                .unwrap_or(0)
                > 0
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An elapsed budget window rolls the spend to zero; window 0 keeps cumulative (issue C2).
    #[test]
    fn dp_budget_window_rolls_over_when_elapsed() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_window_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        store.add_dp_spend("a", 2.0, 0.0, 3600).expect("spend");
        assert!((store.dp_spent("a", 3600).expect("read").0 - 2.0).abs() < 1e-12);

        // Age the window anchor by two hours so the one-hour window has elapsed.
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE dp_budget SET window_started_at = window_started_at - 7200 WHERE tenant = 'a'",
                [],
            )
            .expect("age window");
        }
        assert_eq!(
            store.dp_spent("a", 3600).expect("read after roll"),
            (0.0, 0.0)
        );

        // Window disabled (0) is cumulative across calls.
        store.add_dp_spend("a", 1.0, 0.0, 0).expect("spend again");
        assert!((store.dp_spent("a", 0).expect("read cumulative").0 - 1.0).abs() < 1e-12);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tenant DP window overrides are stored, isolated per tenant, and clearable (issue C2).
    #[test]
    fn dp_window_override_is_per_tenant_and_clearable() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_dpwin_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        // No override by default.
        assert_eq!(store.get_dp_window("a").expect("read"), None);
        store.set_dp_window("a", 3600, "a").expect("set a");
        // An explicit 0 is a stored override, not "unset".
        store.set_dp_window("b", 0, "b").expect("set b");
        assert_eq!(store.get_dp_window("a").expect("read a"), Some(3600));
        assert_eq!(store.get_dp_window("b").expect("read b"), Some(0));
        assert_eq!(store.get_dp_window("c").expect("read c"), None);

        // Clearing is tenant-scoped and reports whether a row existed.
        assert!(store.clear_dp_window("a", "a").expect("clear a"));
        assert_eq!(store.get_dp_window("a").expect("read a"), None);
        assert!(!store.clear_dp_window("a", "a").expect("clear a again"));
        assert_eq!(store.get_dp_window("b").expect("read b"), Some(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Setting a window re-anchors the existing budget row without wiping spend (issue C2).
    #[test]
    fn setting_dp_window_reanchors_without_wiping_spend() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_dpwin_anchor_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        store.add_dp_spend("a", 2.0, 0.0, 0).expect("spend");
        // Age the anchor far beyond the window that is about to be configured.
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE dp_budget SET window_started_at = window_started_at - 100000 WHERE tenant = 'a'",
                [],
            )
            .expect("age window");
        }

        store.set_dp_window("a", 3600, "a").expect("set window");
        // The anchor moved to now, so the fresh one-hour window retains the spend.
        assert!((store.dp_spent("a", 3600).expect("read").0 - 2.0).abs() < 1e-12);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DP window override changes append a tenant-scoped audit history (issue C2).
    #[test]
    fn dp_window_changes_are_audited_per_tenant() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_dpwin_hist_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        store.set_dp_window("a", 3600, "a").expect("set a");
        store.set_dp_window("a", 0, "admin").expect("admin set a");
        store.set_dp_window("b", 60, "b").expect("set b");
        assert!(store.clear_dp_window("a", "a").expect("clear a"));

        let rows = store
            .list_dp_window_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].action, "clear");
        assert_eq!(rows[0].old_window_secs, Some(0));
        assert_eq!(rows[0].new_window_secs, None);
        assert_eq!(rows[0].changed_by, "a");
        assert_eq!(rows[1].action, "set");
        assert_eq!(rows[1].old_window_secs, Some(3600));
        assert_eq!(rows[1].new_window_secs, Some(0));
        assert_eq!(rows[1].changed_by, "admin");
        assert_eq!(rows[2].action, "set");
        assert_eq!(rows[2].old_window_secs, None);
        assert_eq!(rows[2].new_window_secs, Some(3600));

        // Another tenant sees only its own trail.
        let rows_b = store
            .list_dp_window_history("b", 100, 0, None)
            .expect("history b");
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0].changed_by, "b");

        // A clear that removes nothing records nothing.
        assert!(!store.clear_dp_window("a", "a").expect("clear again"));
        assert_eq!(
            store
                .list_dp_window_history("a", 100, 0, None)
                .expect("history a")
                .len(),
            3
        );

        // Cursor paging stays newest-first.
        let first = store
            .list_dp_window_history("a", 1, 0, None)
            .expect("page1");
        assert_eq!(first.len(), 1);
        let second = store
            .list_dp_window_history("a", 10, 0, Some(first[0].id))
            .expect("page2");
        assert_eq!(second.len(), 2);
        assert!(second[0].id < first[0].id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The DP window override change history is capped independently from the
    /// policy-history cap (issue C2).
    #[test]
    fn dp_window_history_is_pruned_to_its_own_cap() {
        let db = unique_db("dpwin_hist_cap");
        // Policy cap of 1, DP window cap of 3: the two trails must not share a cap.
        let store = Store::open_at_with_retention(&db, 1, 0, 3, DEFAULT_POLICY_TTL_HISTORY_MAX);

        for i in 1..=5 {
            store.set_dp_window("a", i * 60, "a").expect("set a");
        }
        store.set_dp_window("b", 60, "b").expect("set b");

        let hist_a = store
            .list_dp_window_history("a", 100, 0, None)
            .expect("dp history a");
        assert_eq!(hist_a.len(), 3, "own cap keeps the newest 3");
        assert_eq!(hist_a[0].new_window_secs, Some(300));

        // The policy history is bounded by the separate policy cap.
        for i in 1..=3 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set policy a");
        }
        assert_eq!(
            store
                .list_policy_history("a", 100, 0, None)
                .expect("policy history a")
                .len(),
            1,
            "policy cap is independent of the DP window cap"
        );

        assert_eq!(
            store
                .list_dp_window_history("b", 100, 0, None)
                .expect("dp history b")
                .len(),
            1,
            "pruning is tenant-scoped"
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// Tenant policy packs are stored and isolated per tenant (issue C2).
    #[test]
    fn tenant_policies_are_namespaced_per_tenant() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_pol_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        // Unknown tenants have no stored pack.
        assert!(store.get_tenant_policy("a").expect("read").is_none());

        store
            .set_tenant_policy("a", r#"{"id":"a-pack"}"#, "a")
            .expect("write a");
        store
            .set_tenant_policy("b", r#"{"id":"b-pack"}"#, "b")
            .expect("write b");

        // Each tenant reads only its own pack.
        assert_eq!(
            store.get_tenant_policy("a").expect("read a").as_deref(),
            Some(r#"{"id":"a-pack"}"#)
        );
        assert_eq!(
            store.get_tenant_policy("b").expect("read b").as_deref(),
            Some(r#"{"id":"b-pack"}"#)
        );

        // Replacing a pack only affects that tenant.
        store
            .set_tenant_policy("a", r#"{"id":"a-v2"}"#, "a")
            .expect("rewrite a");
        assert_eq!(
            store.get_tenant_policy("a").expect("reread a").as_deref(),
            Some(r#"{"id":"a-v2"}"#)
        );
        assert_eq!(
            store.get_tenant_policy("b").expect("reread b").as_deref(),
            Some(r#"{"id":"b-pack"}"#)
        );

        // Deleting a pack is tenant-scoped.
        assert!(store.delete_tenant_policy("a", "a").expect("delete a"));
        assert!(store.get_tenant_policy("a").expect("read a").is_none());
        assert!(store.get_tenant_policy("b").expect("read b").is_some());
        assert!(!store.delete_tenant_policy("a", "a").expect("delete again"));

        // The change history is append-only and tenant-scoped: set, replace, delete.
        let hist_a = store
            .list_policy_history("a", 10, 0, None)
            .expect("history a");
        let actions: Vec<&str> = hist_a.iter().map(|h| h.action.as_str()).collect();
        assert_eq!(actions, vec!["delete", "set", "set"], "{hist_a:?}");
        assert_eq!(hist_a[0].changed_by, "a");
        assert_eq!(
            hist_a[0].old_policy_json.as_deref(),
            Some(r#"{"id":"a-v2"}"#)
        );
        assert!(hist_a[0].new_policy_json.is_none());
        assert!(hist_a[1].old_policy_json.is_some());
        // tenant-b's history is separate and untouched by a's deletes.
        let hist_b = store
            .list_policy_history("b", 10, 0, None)
            .expect("history b");
        assert_eq!(hist_b.len(), 1);
        assert_eq!(hist_b[0].action, "set");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The retention cap parser rejects disabled/invalid values (issue C2).
    #[test]
    fn policy_history_max_resolver_falls_back_to_default() {
        assert_eq!(resolve_policy_history_max(None), DEFAULT_POLICY_HISTORY_MAX);
        assert_eq!(resolve_policy_history_max(Some("5")), 5);
        assert_eq!(
            resolve_policy_history_max(Some("0")),
            DEFAULT_POLICY_HISTORY_MAX
        );
        assert_eq!(
            resolve_policy_history_max(Some("not-a-number")),
            DEFAULT_POLICY_HISTORY_MAX
        );
    }

    /// The DP window history cap parser rejects disabled/invalid values and
    /// defaults independently from the policy-history cap (issue C2).
    #[test]
    fn dp_window_history_max_resolver_falls_back_to_default() {
        assert_eq!(
            resolve_dp_window_history_max(None),
            DEFAULT_DP_WINDOW_HISTORY_MAX
        );
        assert_eq!(resolve_dp_window_history_max(Some("5")), 5);
        assert_eq!(
            resolve_dp_window_history_max(Some("0")),
            DEFAULT_DP_WINDOW_HISTORY_MAX
        );
        assert_eq!(
            resolve_dp_window_history_max(Some("not-a-number")),
            DEFAULT_DP_WINDOW_HISTORY_MAX
        );
    }

    /// The policy-history retention-window change history cap parser rejects
    /// disabled/invalid values and defaults independently from the pack cap
    /// (issue C2).
    #[test]
    fn policy_ttl_history_max_resolver_falls_back_to_default() {
        assert_eq!(
            resolve_policy_ttl_history_max(None),
            DEFAULT_POLICY_TTL_HISTORY_MAX
        );
        assert_eq!(resolve_policy_ttl_history_max(Some("5")), 5);
        assert_eq!(
            resolve_policy_ttl_history_max(Some("0")),
            DEFAULT_POLICY_TTL_HISTORY_MAX
        );
        assert_eq!(
            resolve_policy_ttl_history_max(Some("not-a-number")),
            DEFAULT_POLICY_TTL_HISTORY_MAX
        );
    }

    /// The retention-window parser is opt-in: unset/invalid/zero disable expiry
    /// (issue C2).
    #[test]
    fn policy_history_ttl_resolver_defaults_to_disabled() {
        assert_eq!(resolve_policy_history_ttl(None), 0);
        assert_eq!(resolve_policy_history_ttl(Some("3600")), 3600);
        assert_eq!(resolve_policy_history_ttl(Some("0")), 0);
        assert_eq!(resolve_policy_history_ttl(Some("not-a-number")), 0);
    }

    /// A disabled window never filters any row (issue C2).
    #[test]
    fn history_cutoff_keeps_all_rows_when_disabled() {
        assert_eq!(history_cutoff(0, 1_000_000), 0);
        assert_eq!(history_cutoff(60, 1_000_000), 999_940);
    }

    /// The sweep-interval parser defaults to cleaning and honours an opt-out
    /// (issue C2).
    #[test]
    fn policy_history_sweep_resolver_defaults_on_and_allows_disable() {
        assert_eq!(
            resolve_policy_history_sweep(None),
            DEFAULT_POLICY_HISTORY_SWEEP_SECS
        );
        assert_eq!(resolve_policy_history_sweep(Some("60")), 60);
        assert_eq!(resolve_policy_history_sweep(Some("0")), 0);
        assert_eq!(
            resolve_policy_history_sweep(Some("not-a-number")),
            DEFAULT_POLICY_HISTORY_SWEEP_SECS
        );
    }

    /// The sweep physically removes expired rows for idle tenants without a
    /// write, while an explicit `0` override protects that tenant (issue C2).
    #[test]
    fn policy_history_sweep_removes_expired_rows_for_idle_tenants() {
        let db = unique_db("hist_sweep");
        let store = Store::open_at_with_history(&db, DEFAULT_POLICY_HISTORY_MAX, 3600);

        for i in 1..=2 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }
        store
            .set_tenant_policy("b", r#"{"id":"b-1"}"#, "b")
            .expect("set b");
        // Tenant c disables time-based expiry with an explicit `0` override.
        store
            .set_policy_history_ttl("c", 0, "c")
            .expect("override c");
        store
            .set_tenant_policy("c", r#"{"id":"c-1"}"#, "c")
            .expect("set c");

        // Age every row past the one-hour window.
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE tenant_policy_history SET changed_at = ?1",
                params![now_epoch() - 7200],
            )
            .expect("age rows");
        }

        // No write happens: the sweep alone must clean up the expired rows.
        let removed = store.sweep_expired_policy_history().expect("sweep");
        assert_eq!(removed, 3, "a (2) + b (1) expired rows are removed");

        {
            let conn = Connection::open(&db).expect("open raw");
            let count = |tenant: &str| -> i64 {
                conn.query_row(
                    "SELECT COUNT(*) FROM tenant_policy_history WHERE tenant = ?1",
                    params![tenant],
                    |row| row.get(0),
                )
                .expect("count rows")
            };
            assert_eq!(count("a"), 0);
            assert_eq!(count("b"), 0);
            assert_eq!(
                count("c"),
                1,
                "an explicit 0 override disables expiry for c"
            );
        }

        // A second sweep has nothing left to remove.
        assert_eq!(
            store.sweep_expired_policy_history().expect("sweep again"),
            0
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// The sweep enforces the count cap for idle tenants whose cap was lowered
    /// after their rows were written, covering both the pack history and the
    /// override change history — and discovers override-only tenants (issue C2).
    #[test]
    fn policy_history_sweep_enforces_count_cap_for_idle_tenants() {
        let db = unique_db("hist_sweep_cap");
        // Populate under a generous cap so no write prunes anything.
        let seed = Store::open_at_with_history_max(&db, 100);
        for i in 1..=5 {
            seed.set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }
        // Tenant b only ever changed its retention-window override.
        for i in 1..=5 {
            seed.set_policy_history_ttl("b", i, "b").expect("set b ttl");
        }

        // A later deployment lowers the caps; the sweep alone must trim both.
        let store = Store::open_at_with_retention(&db, 2, 0, DEFAULT_DP_WINDOW_HISTORY_MAX, 2);
        let removed = store.sweep_expired_policy_history().expect("sweep");
        assert_eq!(
            removed, 6,
            "a: 3 pack rows + b: 3 override rows over the cap"
        );

        assert_eq!(
            store
                .list_policy_history("a", 100, 0, None)
                .expect("history a")
                .len(),
            2
        );
        assert_eq!(
            store
                .list_policy_history_ttl_history("b", 100, 0, None)
                .expect("history b")
                .len(),
            2,
            "an override-only tenant is discovered and capped"
        );

        // A second sweep has nothing left to remove.
        assert_eq!(
            store.sweep_expired_policy_history().expect("sweep again"),
            0
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// The periodic sweep records in-memory observability: the completed run
    /// count, the last completion time, and the rows removed by the last run
    /// (issue C2). A restart resets them — no DB persistence, no coordination.
    #[test]
    fn policy_sweep_records_observability_stats() {
        let db = unique_db("hist_sweep_stats");

        // Seed rows under a generous cap, then sweep under a lower one.
        let seed = Store::open_at_with_history_max(&db, 100);
        for i in 1..=5 {
            seed.set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }

        let store = Store::open_at_with_retention(&db, 2, 0, DEFAULT_DP_WINDOW_HISTORY_MAX, 2);

        // Before any sweep the counters are at their zero defaults.
        let fresh = store.policy_sweep_stats();
        assert_eq!(fresh.runs, 0);
        assert_eq!(fresh.last_sweep_epoch, 0);
        assert_eq!(fresh.last_removed, 0);

        let removed = store.sweep_expired_policy_history().expect("sweep");
        assert_eq!(removed, 3, "a: 3 pack rows over the cap of 2");

        let after = store.policy_sweep_stats();
        assert_eq!(after.runs, 1, "one completed sweep is recorded");
        assert!(
            after.last_sweep_epoch > 0,
            "the completion time is recorded"
        );
        assert_eq!(
            after.last_removed, 3,
            "the last run's removal count is recorded"
        );

        // A second, empty sweep still advances the run count and updates the
        // time, and the last-removed count reflects the newest (zero) result.
        assert_eq!(
            store.sweep_expired_policy_history().expect("sweep again"),
            0
        );
        let again = store.policy_sweep_stats();
        assert_eq!(again.runs, 2);
        assert!(again.last_sweep_epoch >= after.last_sweep_epoch);
        assert_eq!(again.last_removed, 0);

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// Each change prunes the tenant's history to the newest `max` rows,
    /// leaving other tenants untouched (issue C2).
    #[test]
    fn policy_history_is_pruned_to_retention_cap() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_hist_cap_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at_with_history_max(&db, 3);

        for i in 1..=5 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }
        store
            .set_tenant_policy("b", r#"{"id":"b-1"}"#, "b")
            .expect("set b");

        let hist_a = store
            .list_policy_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(hist_a.len(), 3, "cap keeps the newest 3");
        // Newest-first: a-5, a-4, a-3 (a-1/a-2 pruned).
        assert_eq!(
            hist_a[0].new_policy_json.as_deref(),
            Some(r#"{"id":"a-5"}"#)
        );
        assert_eq!(
            hist_a[2].new_policy_json.as_deref(),
            Some(r#"{"id":"a-3"}"#)
        );

        let hist_b = store
            .list_policy_history("b", 100, 0, None)
            .expect("history b");
        assert_eq!(hist_b.len(), 1, "pruning is tenant-scoped");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retention window hides expired rows on read and physically removes them
    /// on the next change, while other tenants are untouched (issue C2).
    #[test]
    fn policy_history_expires_after_retention_window() {
        let db = unique_db("hist_ttl");
        let store = Store::open_at_with_history(&db, DEFAULT_POLICY_HISTORY_MAX, 3600);

        for i in 1..=3 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }
        store
            .set_tenant_policy("b", r#"{"id":"b-1"}"#, "b")
            .expect("set b");

        // Age a's first two changes past the one-hour window.
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE tenant_policy_history SET changed_at = ?1
                 WHERE tenant = 'a' AND id <= 2",
                params![now_epoch() - 7200],
            )
            .expect("age rows");
        }

        // Expired rows are hidden even before a write prunes them.
        let hist_a = store
            .list_policy_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(hist_a.len(), 1, "only the fresh change is served");
        assert_eq!(
            hist_a[0].new_policy_json.as_deref(),
            Some(r#"{"id":"a-3"}"#)
        );

        // The next change prunes the expired rows from disk.
        store
            .set_tenant_policy("a", r#"{"id":"a-4"}"#, "a")
            .expect("set a");
        {
            let conn = Connection::open(&db).expect("open raw");
            let remaining: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM tenant_policy_history WHERE tenant = 'a'",
                    [],
                    |row| row.get(0),
                )
                .expect("count a rows");
            assert_eq!(remaining, 2, "expired rows are deleted on write");
        }
        // b's older-than-window risk does not apply; its single row is fresh.
        assert_eq!(
            store
                .list_policy_history("b", 100, 0, None)
                .expect("history b")
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// A per-tenant retention-window override is stored/read/cleared in isolation
    /// and is distinct from the global default (issue C2).
    #[test]
    fn policy_history_ttl_override_is_per_tenant_and_clearable() {
        let db = unique_db("hist_ttl_override");
        // Global window disabled; only overrides can expire rows.
        let store = Store::open_at(&db);
        assert_eq!(store.policy_history_ttl_default(), 0);

        assert_eq!(store.get_policy_history_ttl("a").expect("read a"), None);
        store.set_policy_history_ttl("a", 3600, "a").expect("set a");
        store.set_policy_history_ttl("b", 0, "b").expect("set b");

        assert_eq!(
            store.get_policy_history_ttl("a").expect("read a"),
            Some(3600)
        );
        // An explicit `0` override differs from having no override.
        assert_eq!(store.get_policy_history_ttl("b").expect("read b"), Some(0));
        assert_eq!(store.get_policy_history_ttl("c").expect("read c"), None);

        assert!(store.clear_policy_history_ttl("a", "a").expect("clear a"));
        assert_eq!(store.get_policy_history_ttl("a").expect("read a"), None);
        assert!(
            !store
                .clear_policy_history_ttl("a", "a")
                .expect("clear a again")
        );
        assert_eq!(store.get_policy_history_ttl("b").expect("read b"), Some(0));

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// Every set/clear of a per-tenant retention-window override appends a
    /// who/when/previous-value record, scoped to the tenant (issue C2).
    #[test]
    fn policy_history_ttl_change_history_records_set_and_clear() {
        let db = unique_db("hist_ttl_change");
        let store = Store::open_at(&db);

        assert!(
            store
                .list_policy_history_ttl_history("a", 100, 0, None)
                .expect("empty")
                .is_empty()
        );

        store.set_policy_history_ttl("a", 3600, "a").expect("set 1");
        store
            .set_policy_history_ttl("a", 0, "admin")
            .expect("set 2");
        store.set_policy_history_ttl("b", 60, "b").expect("set b");

        let hist = store
            .list_policy_history_ttl_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(hist.len(), 2, "newest-first set records");
        assert_eq!(hist[0].action, "set");
        assert_eq!(hist[0].old_ttl_secs, Some(3600));
        assert_eq!(hist[0].new_ttl_secs, Some(0));
        assert_eq!(hist[0].changed_by, "admin");
        assert_eq!(hist[1].action, "set");
        assert_eq!(
            hist[1].old_ttl_secs, None,
            "first set has no previous value"
        );
        assert_eq!(hist[1].new_ttl_secs, Some(3600));
        assert_eq!(hist[1].changed_by, "a");

        assert!(store.clear_policy_history_ttl("a", "a").expect("clear a"));
        let hist = store
            .list_policy_history_ttl_history("a", 100, 0, None)
            .expect("history a after clear");
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].action, "clear");
        assert_eq!(hist[0].old_ttl_secs, Some(0));
        assert_eq!(hist[0].new_ttl_secs, None, "a clear has no new value");

        // A clear that removes nothing records nothing.
        assert!(
            !store
                .clear_policy_history_ttl("a", "a")
                .expect("clear a again")
        );
        assert_eq!(
            store
                .list_policy_history_ttl_history("a", 100, 0, None)
                .expect("history a after no-op")
                .len(),
            3
        );

        // History is tenant-scoped.
        assert_eq!(
            store
                .list_policy_history_ttl_history("b", 100, 0, None)
                .expect("history b")
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// The retention-window change history is capped per tenant and pages
    /// newest-first (issue C2).
    #[test]
    fn policy_history_ttl_change_history_is_pruned_and_paginates() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_hist_ttl_cap_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at_with_retention(
            &db,
            DEFAULT_POLICY_HISTORY_MAX,
            0,
            DEFAULT_DP_WINDOW_HISTORY_MAX,
            2,
        );

        for i in 1..=4 {
            store.set_policy_history_ttl("a", i, "a").expect("set a");
        }

        let hist = store
            .list_policy_history_ttl_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(hist.len(), 2, "cap keeps the newest 2");
        assert_eq!(hist[0].new_ttl_secs, Some(4));
        assert_eq!(hist[1].new_ttl_secs, Some(3));

        let page = store
            .list_policy_history_ttl_history("a", 1, 1, None)
            .expect("page");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].new_ttl_secs, Some(3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The policy-history retention-window override change history is capped
    /// independently from the pack-history cap (issue C2).
    #[test]
    fn policy_ttl_history_is_pruned_to_its_own_cap() {
        let db = unique_db("policy_ttl_hist_cap");
        // Pack cap of 1, TTL override history cap of 3: independent trails.
        let store = Store::open_at_with_retention(&db, 1, 0, DEFAULT_DP_WINDOW_HISTORY_MAX, 3);

        for i in 1..=5 {
            store
                .set_policy_history_ttl("a", i, "a")
                .expect("set a ttl");
        }
        store
            .set_policy_history_ttl("b", 60, "b")
            .expect("set b ttl");

        let hist_a = store
            .list_policy_history_ttl_history("a", 100, 0, None)
            .expect("ttl history a");
        assert_eq!(hist_a.len(), 3, "own cap keeps the newest 3");
        assert_eq!(hist_a[0].new_ttl_secs, Some(5));

        // The pack history is bounded by the separate pack cap.
        for i in 1..=3 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set policy a");
        }
        assert_eq!(
            store
                .list_policy_history("a", 100, 0, None)
                .expect("policy history a")
                .len(),
            1,
            "pack cap is independent of the TTL history cap"
        );

        assert_eq!(
            store
                .list_policy_history_ttl_history("b", 100, 0, None)
                .expect("ttl history b")
                .len(),
            1,
            "pruning is tenant-scoped"
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// The retention-window change history pages by id cursor
    /// (`id < before`) instead of `OFFSET`, newest-first (issue C2).
    #[test]
    fn policy_history_ttl_change_history_paginates_by_id_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_hist_ttl_cursor_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        for i in 1..=5 {
            store.set_policy_history_ttl("a", i, "a").expect("set a");
        }

        let page = |limit: usize, before: Option<i64>| {
            store
                .list_policy_history_ttl_history("a", limit, 0, before)
                .expect("history page")
        };
        let ttls = |rows: &[PolicyHistoryTtlChangeRecord]| -> Vec<u64> {
            rows.iter().filter_map(|r| r.new_ttl_secs).collect()
        };

        let first = page(2, None);
        assert_eq!(ttls(&first), vec![5, 4]);
        let cursor = first.last().expect("first page non-empty").id;

        let second = page(2, Some(cursor));
        assert_eq!(ttls(&second), vec![3, 2]);
        let cursor = second.last().expect("second page non-empty").id;

        assert_eq!(ttls(&page(2, Some(cursor))), vec![1]);

        // A cursor at or below the oldest id yields an empty page.
        assert!(page(2, Some(0)).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A per-tenant retention window expires only that tenant's rows: reads hide
    /// them and the next change prunes them from disk, while another tenant with
    /// no override keeps its aged rows (issue C2).
    #[test]
    fn policy_history_ttl_override_expires_only_that_tenant() {
        let db = unique_db("hist_ttl_tenant");
        // Global window disabled, so only a's override can expire rows.
        let store = Store::open_at(&db);
        store
            .set_policy_history_ttl("a", 3600, "a")
            .expect("override a ttl");

        for i in 1..=3 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }
        store
            .set_tenant_policy("b", r#"{"id":"b-1"}"#, "b")
            .expect("set b");

        // Age both tenants' rows past the one-hour window.
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE tenant_policy_history SET changed_at = ?1
                 WHERE id <= 2",
                params![now_epoch() - 7200],
            )
            .expect("age rows");
        }

        // a's override hides the aged rows; b's disabled global window keeps them.
        let hist_a = store
            .list_policy_history("a", 100, 0, None)
            .expect("history a");
        assert_eq!(hist_a.len(), 1, "a's override expires aged rows");
        assert_eq!(
            hist_a[0].new_policy_json.as_deref(),
            Some(r#"{"id":"a-3"}"#)
        );
        assert_eq!(
            store
                .list_policy_history("b", 100, 0, None)
                .expect("history b")
                .len(),
            1,
            "b has no override, so its aged row survives"
        );

        // The next change prunes a's expired rows using its override.
        store
            .set_tenant_policy("a", r#"{"id":"a-4"}"#, "a")
            .expect("set a");
        {
            let conn = Connection::open(&db).expect("open raw");
            let remaining: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM tenant_policy_history WHERE tenant = 'a'",
                    [],
                    |row| row.get(0),
                )
                .expect("count a rows");
            assert_eq!(remaining, 2, "expired rows are deleted on write");
        }

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// History pages newest-first via `limit`/`offset` (issue C2).
    #[test]
    fn policy_history_paginates_newest_first() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_hist_page_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        for i in 1..=5 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }

        let page = |offset| {
            store
                .list_policy_history("a", 2, offset, None)
                .expect("history page")
        };
        let ids = |rows: &[PolicyChangeRecord]| -> Vec<String> {
            rows.iter()
                .map(|r| r.new_policy_json.clone().unwrap_or_default())
                .collect()
        };

        assert_eq!(ids(&page(0)), vec![r#"{"id":"a-5"}"#, r#"{"id":"a-4"}"#]);
        assert_eq!(ids(&page(2)), vec![r#"{"id":"a-3"}"#, r#"{"id":"a-2"}"#]);
        assert_eq!(ids(&page(4)), vec![r#"{"id":"a-1"}"#]);
        assert!(page(6).is_empty(), "offset past the end is empty");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// History can be paged by id cursor (`id < before`) instead of `OFFSET`,
    /// so pages stay correct when older rows are pruned between calls (issue C2).
    #[test]
    fn policy_history_paginates_by_id_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_hist_cursor_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = dir.join("xazz.db");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_at(&db);

        for i in 1..=5 {
            store
                .set_tenant_policy("a", &format!(r#"{{"id":"a-{i}"}}"#), "a")
                .expect("set a");
        }

        let page = |limit: usize, before: Option<i64>| {
            store
                .list_policy_history("a", limit, 0, before)
                .expect("history page")
        };
        let ids = |rows: &[PolicyChangeRecord]| -> Vec<String> {
            rows.iter()
                .map(|r| r.new_policy_json.clone().unwrap_or_default())
                .collect()
        };

        let first = page(2, None);
        assert_eq!(ids(&first), vec![r#"{"id":"a-5"}"#, r#"{"id":"a-4"}"#]);
        let cursor = first.last().expect("first page non-empty").id;

        let second = page(2, Some(cursor));
        assert_eq!(ids(&second), vec![r#"{"id":"a-3"}"#, r#"{"id":"a-2"}"#]);
        let cursor = second.last().expect("second page non-empty").id;

        assert_eq!(ids(&page(2, Some(cursor))), vec![r#"{"id":"a-1"}"#]);

        // A cursor at or below the oldest id yields an empty page.
        assert!(page(2, Some(0)).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xazz_store_{tag}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("xazz.db")
    }

    /// A reservation holds the tenant's whole remaining envelope until settled,
    /// and settling bills only the actual spend (issue C2, multi-instance).
    #[test]
    fn dp_reservation_serializes_and_settles_actual_spend() {
        let db = unique_db("reserve");
        let store = Store::open_at(&db);

        // The first reservation takes the full remaining envelope.
        let r1 = store
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reserve")
            .expect("first reservation granted");
        assert!((r1.epsilon - 10.0).abs() < 1e-12);
        assert!((r1.delta - 1e-4).abs() < 1e-15);

        // A live reservation blocks a second one for the same tenant...
        assert!(
            store
                .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
                .expect("reserve again")
                .is_none()
        );
        // ...but not for other tenants (isolation).
        assert!(
            store
                .reserve_dp_budget("b", 10.0, 1e-4, 0, 3600)
                .expect("reserve b")
                .is_some()
        );

        // Settling bills only the actual spend and frees the reservation.
        store
            .settle_dp_reservation("a", &r1.id, 2.5, 0.0, 0)
            .expect("settle");
        assert!((store.dp_spent("a", 0).expect("spent").0 - 2.5).abs() < 1e-12);
        // Tenant b's reservation was untouched by a's spend.
        assert!((store.dp_spent("b", 0).expect("spent b").0).abs() < 1e-12);

        // The remaining envelope is available again.
        let r2 = store
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reserve after settle")
            .expect("second reservation granted");
        assert!((r2.epsilon - 7.5).abs() < 1e-12);

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// Two `Store`s over the same file model two server instances: only one can
    /// hold a tenant's reservation at a time (issue C2, multi-instance).
    #[test]
    fn dp_reservation_is_exclusive_across_store_instances() {
        let db = unique_db("reserve_x");
        let store1 = Store::open_at(&db);
        let store2 = Store::open_at(&db);

        let r1 = store1
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reserve 1")
            .expect("instance 1 granted");
        // The second instance sees the live reservation and must fail-closed.
        assert!(
            store2
                .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
                .expect("reserve 2")
                .is_none()
        );

        store1
            .settle_dp_reservation("a", &r1.id, 1.0, 0.0, 0)
            .expect("settle");

        // Once released, the other instance can reserve what is left.
        let r2 = store2
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reserve after settle")
            .expect("instance 2 granted");
        assert!((r2.epsilon - 9.0).abs() < 1e-12);

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// An expired reservation is reclaimed by the next reserve, and a stale
    /// settle cannot release the newer holder's reservation (issue C2).
    #[test]
    fn expired_dp_reservation_is_reclaimed_and_stale_settle_is_inert() {
        let db = unique_db("reserve_ttl");
        let store = Store::open_at(&db);

        let stale = store
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reserve")
            .expect("granted");
        // Age the reservation so its TTL has elapsed (simulates a crashed instance).
        {
            let conn = Connection::open(&db).expect("open raw");
            conn.execute(
                "UPDATE dp_reservation SET expires_at = 0 WHERE tenant = 'a'",
                [],
            )
            .expect("expire reservation");
        }

        // The expired reservation is reclaimed and the full envelope is available.
        let fresh = store
            .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
            .expect("reclaim")
            .expect("reclaimed");
        assert!((fresh.epsilon - 10.0).abs() < 1e-12);
        assert_ne!(fresh.id, stale.id);

        // A stale settle still bills its run's spend, but must not release the
        // fresh reservation.
        store
            .settle_dp_reservation("a", &stale.id, 3.0, 0.0, 0)
            .expect("stale settle");
        assert!((store.dp_spent("a", 0).expect("spent").0 - 3.0).abs() < 1e-12);
        assert!(
            store
                .reserve_dp_budget("a", 10.0, 1e-4, 0, 3600)
                .expect("reserve")
                .is_none(),
            "stale settle must not release the fresh holder's reservation"
        );

        // The stale token is recorded so the "billed but not released" event is
        // auditable (2026-12-04), and the record is tenant-scoped.
        let stale_rows = store
            .list_dp_stale_settles("a", 50, 0, None)
            .expect("stale history");
        assert_eq!(stale_rows.len(), 1);
        assert_eq!(stale_rows[0].reservation_id, stale.id);
        assert!((stale_rows[0].epsilon - 3.0).abs() < 1e-12);
        assert!(
            store
                .list_dp_stale_settles("b", 50, 0, None)
                .expect("other tenant")
                .is_empty()
        );

        // Releasing a live reservation is not stale and records nothing.
        store
            .settle_dp_reservation("a", &fresh.id, 0.0, 0.0, 0)
            .expect("fresh settle");
        assert_eq!(
            store
                .list_dp_stale_settles("a", 50, 0, None)
                .expect("stale history")
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}
