//! Run state in DuckDB (`~/.tome/tome.duckdb`). Only the daemon opens it:
//! DuckDB allows a single read-write process, so every access goes through
//! the daemon.
//!
//! The store keeps runs (with project path and the resolved workflow snapshot
//! taken at start), the step status/history the orchestrator reports, the
//! index of raw log files under `~/.tome/runs/<run-id>/<step>.log`, and the
//! worktrees a run created (so gc can remove them).

use crate::ids::RunId;
use crate::output::{CliError, CliResult};
use crate::role::Mode;
use anyhow::Context;
use chrono::{NaiveDateTime, Utc};
use duckdb::{params, Config, Connection, OptionalExt, Row};
use serde::Serialize;
use serde_json::{Map, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

mod attachments;
mod events;
mod hosted;
mod queues;
mod triggers;
mod workers;

pub use events::{check_payload, BusEvent, Delivery, DeliveryState, NewEvent, Subscriber};
pub use hosted::{HostedStatus, HostedWorker, NewHosted};
pub use queues::Pulled;
pub use triggers::{Fire, NewFire, Project};
pub use workers::{check_name, Group, NewWorker, Worker, WorkerEnd, WorkerHistory, WorkerStatus};

/// Schema migrations, applied in order. Never edit a released entry; append
/// a new one instead. The daemon applies pending ones on startup.
const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    "
    CREATE SEQUENCE run_id_seq START 1;
    CREATE TABLE runs (
        id                BIGINT PRIMARY KEY,
        workflow_name     VARCHAR NOT NULL,
        workflow_path     VARCHAR,
        project_path      VARCHAR,
        params            VARCHAR NOT NULL,
        workflow_snapshot VARCHAR NOT NULL,
        status            VARCHAR NOT NULL,
        reason            VARCHAR,
        summary           VARCHAR,
        created_at        TIMESTAMP NOT NULL,
        finished_at       TIMESTAMP
    );
    CREATE TABLE steps (
        run_id      BIGINT NOT NULL,
        name        VARCHAR NOT NULL,
        status      VARCHAR NOT NULL,
        attempts    INTEGER NOT NULL,
        message     VARCHAR,
        started_at  TIMESTAMP,
        finished_at TIMESTAMP,
        PRIMARY KEY (run_id, name)
    );
    CREATE SEQUENCE step_event_seq START 1;
    CREATE TABLE step_events (
        id      BIGINT PRIMARY KEY DEFAULT nextval('step_event_seq'),
        run_id  BIGINT NOT NULL,
        step    VARCHAR NOT NULL,
        event   VARCHAR NOT NULL,
        message VARCHAR,
        occurred_at TIMESTAMP NOT NULL
    );
    CREATE TABLE logs (
        run_id     BIGINT NOT NULL,
        step       VARCHAR NOT NULL,
        path       VARCHAR NOT NULL,
        size       BIGINT NOT NULL,
        tail       VARCHAR NOT NULL,
        updated_at TIMESTAMP NOT NULL,
        PRIMARY KEY (run_id, step)
    );
    CREATE TABLE worktrees (
        run_id     BIGINT NOT NULL,
        path       VARCHAR NOT NULL,
        repo_path  VARCHAR,
        branch     VARCHAR,
        created_at TIMESTAMP NOT NULL,
        PRIMARY KEY (run_id, path)
    );
    ",
    // 2: agent sessions (the orchestrator's, and later workers')
    "
    CREATE TABLE sessions (
        run_id     BIGINT NOT NULL,
        name       VARCHAR NOT NULL,
        role       VARCHAR NOT NULL,
        backend    VARCHAR NOT NULL,
        socket     VARCHAR,
        harness    VARCHAR,
        created_at TIMESTAMP NOT NULL,
        PRIMARY KEY (run_id, name)
    );
    ",
    // 3: the backend's own id for a session (a cmux workspace id)
    "ALTER TABLE sessions ADD COLUMN handle VARCHAR;",
    // 4: workers, groups, queues; worktrees remember their base and worker
    "
    CREATE TABLE workers (
        run_id      BIGINT NOT NULL,
        name        VARCHAR NOT NULL,
        kind        VARCHAR NOT NULL,
        status      VARCHAR NOT NULL,
        reason      VARCHAR,
        summary     VARCHAR,
        group_name  VARCHAR,
        harness     VARCHAR,
        command     VARCHAR,
        session     VARCHAR,
        worktree    VARCHAR,
        branch      VARCHAR,
        base        VARCHAR,
        keep_open   BOOLEAN NOT NULL,
        exit_code   INTEGER,
        created_at  TIMESTAMP NOT NULL,
        started_at  TIMESTAMP,
        finished_at TIMESTAMP,
        PRIMARY KEY (run_id, name)
    );
    CREATE TABLE worker_groups (
        run_id      BIGINT NOT NULL,
        name        VARCHAR NOT NULL,
        fail_fast   BOOLEAN NOT NULL,
        closed      BOOLEAN NOT NULL,
        created_at  TIMESTAMP NOT NULL,
        finished_at TIMESTAMP,
        PRIMARY KEY (run_id, name)
    );
    -- Shares the step event sequence so a run's history orders as one.
    CREATE TABLE worker_events (
        id          BIGINT PRIMARY KEY DEFAULT nextval('step_event_seq'),
        run_id      BIGINT NOT NULL,
        worker      VARCHAR,
        group_name  VARCHAR,
        event       VARCHAR NOT NULL,
        message     VARCHAR,
        occurred_at TIMESTAMP NOT NULL
    );
    CREATE TABLE queues (
        run_id     BIGINT NOT NULL,
        name       VARCHAR NOT NULL,
        closed     BOOLEAN NOT NULL,
        created_at TIMESTAMP NOT NULL,
        PRIMARY KEY (run_id, name)
    );
    CREATE SEQUENCE queue_message_seq START 1;
    CREATE TABLE queue_messages (
        id         BIGINT PRIMARY KEY DEFAULT nextval('queue_message_seq'),
        run_id     BIGINT NOT NULL,
        queue      VARCHAR NOT NULL,
        body       VARCHAR NOT NULL,
        sender     VARCHAR NOT NULL,
        created_at TIMESTAMP NOT NULL,
        claimed_by VARCHAR,
        claimed_at TIMESTAMP
    );
    ALTER TABLE worktrees ADD COLUMN base VARCHAR;
    ALTER TABLE worktrees ADD COLUMN worker VARCHAR;
    ",
    // 5: triggers
    "
    ALTER TABLE runs ADD COLUMN trigger_cause VARCHAR;
    CREATE SEQUENCE trigger_fire_seq START 1;
    CREATE TABLE trigger_fires (
        id            BIGINT PRIMARY KEY DEFAULT nextval('trigger_fire_seq'),
        workflow_path VARCHAR NOT NULL,
        workflow_name VARCHAR NOT NULL,
        project_path  VARCHAR,
        trigger_index INTEGER NOT NULL,
        trigger_desc  VARCHAR NOT NULL,
        outcome       VARCHAR NOT NULL,
        message       VARCHAR,
        run_ids       VARCHAR NOT NULL,
        fired_at      TIMESTAMP NOT NULL
    );
    CREATE TABLE projects (
        path          VARCHAR PRIMARY KEY,
        enabled       BOOLEAN NOT NULL,
        registered_at TIMESTAMP NOT NULL
    );
    ",
    // 6: where in its backend a session went (tab, split or workspace)
    "ALTER TABLE sessions ADD COLUMN layout VARCHAR;",
    // 7: the session's own pane or tab (a tmux pane id, a cmux surface id)
    "ALTER TABLE sessions ADD COLUMN pane VARCHAR;",
    // 8: the project message bus: events, and one delivery per subscribing
    // workflow; which lifecycle events a run has had published
    "
    CREATE SEQUENCE bus_event_seq START 1;
    CREATE TABLE bus_events (
        id            BIGINT PRIMARY KEY DEFAULT nextval('bus_event_seq'),
        project_path  VARCHAR NOT NULL,
        topic         VARCHAR NOT NULL,
        payload       VARCHAR NOT NULL,
        sender        VARCHAR NOT NULL,
        sender_run_id BIGINT,
        depth         INTEGER NOT NULL,
        refused       VARCHAR,
        published_at  TIMESTAMP NOT NULL
    );
    CREATE SEQUENCE delivery_seq START 1;
    CREATE TABLE deliveries (
        id            BIGINT PRIMARY KEY DEFAULT nextval('delivery_seq'),
        event_id      BIGINT NOT NULL,
        project_path  VARCHAR NOT NULL,
        workflow_name VARCHAR NOT NULL,
        workflow_path VARCHAR NOT NULL,
        pattern       VARCHAR NOT NULL,
        state         VARCHAR NOT NULL,
        run_ids       VARCHAR NOT NULL,
        updated_at    TIMESTAMP NOT NULL
    );
    ALTER TABLE runs ADD COLUMN announced VARCHAR;
    UPDATE runs SET announced = 'ended' WHERE finished_at IS NOT NULL;
    ",
    // 9: a session's resolved placement (JSON: its settings, where each came
    // from, and any warnings)
    "ALTER TABLE sessions ADD COLUMN placement VARCHAR;",
    // 10: a run's placement state (JSON: its `tome run` flags, the
    // workspace focused when it started, and notes)
    "ALTER TABLE runs ADD COLUMN placement VARCHAR;",
    // 11: queues belong to the project, not a run (run queues are dropped)
    "
    DROP TABLE queue_messages;
    DROP TABLE queues;
    CREATE TABLE queues (
        project_path VARCHAR NOT NULL,
        name         VARCHAR NOT NULL,
        closed       BOOLEAN NOT NULL,
        created_at   TIMESTAMP NOT NULL,
        PRIMARY KEY (project_path, name)
    );
    CREATE TABLE queue_messages (
        id           BIGINT PRIMARY KEY DEFAULT nextval('queue_message_seq'),
        project_path VARCHAR NOT NULL,
        queue        VARCHAR NOT NULL,
        body         VARCHAR NOT NULL,
        sender       VARCHAR NOT NULL,
        created_at   TIMESTAMP NOT NULL,
        claimed_by   VARCHAR,
        claimed_at   TIMESTAMP
    );
    ",
    // 12: how a run is run (`single` or `orchestrated`); runs from before
    // modes were all orchestrated
    "
    ALTER TABLE runs ADD COLUMN mode VARCHAR;
    UPDATE runs SET mode = 'orchestrated';
    ",
    // 13: Herdr's informational agent status for each session
    "ALTER TABLE sessions ADD COLUMN agent_status VARCHAR; ALTER TABLE sessions ADD COLUMN blocked_at VARCHAR;",
    // 14: the run a run resumes (`tome run resume`)
    "ALTER TABLE runs ADD COLUMN resumed_from BIGINT;",
    // 15: where a resumed run's agent is told to start (`--start-at`)
    "ALTER TABLE runs ADD COLUMN resume_start VARCHAR;",
    // 16: custom statuses set with `tome step status`, on each step and on
    // the run (following its active step)
    "ALTER TABLE steps ADD COLUMN custom_status VARCHAR; ALTER TABLE runs ADD COLUMN custom_status VARCHAR;",
    // 17: which hubs (and whether global) each project is attached to;
    // `scope` is a `scope::Shared` key
    "
    CREATE TABLE attachments (
        project_path VARCHAR NOT NULL,
        scope        VARCHAR NOT NULL,
        attached_at  TIMESTAMP NOT NULL,
        PRIMARY KEY (project_path, scope)
    );
    ",
    // 18: the project that published an event; its `project_path` is the
    // bus it's on (a project, or a `scope::Shared` key)
    "ALTER TABLE bus_events ADD COLUMN publisher VARCHAR;",
    // 19: the project a hub's or global's message was claimed from, so
    // detaching returns that project's claims
    "ALTER TABLE queue_messages ADD COLUMN claimer_project VARCHAR;",
    // 20: remote workers: the node a run's worker runs on, and the workers
    // this daemon hosts for other machines' runs
    "
    ALTER TABLE workers ADD COLUMN node VARCHAR;
    CREATE TABLE hosted_workers (
        origin      VARCHAR NOT NULL,
        run_id      BIGINT NOT NULL,
        name        VARCHAR NOT NULL,
        kind        VARCHAR NOT NULL,
        status      VARCHAR NOT NULL,
        session     VARCHAR,
        keep_open   BOOLEAN NOT NULL,
        dir         VARCHAR NOT NULL,
        repo        VARCHAR,
        worktree    VARCHAR,
        branch      VARCHAR,
        exit_code   INTEGER,
        summary     VARCHAR,
        created_at  TIMESTAMP NOT NULL,
        ended_at    TIMESTAMP,
        PRIMARY KEY (origin, run_id, name)
    );
    ",
];

/// How much of a log file is kept in the index as its tail excerpt.
const TAIL_LINES: usize = 20;
const TAIL_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Succeeded => "succeeded",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<RunStatus> {
        Some(match s {
            "queued" => RunStatus::Queued,
            "running" => RunStatus::Running,
            "succeeded" => RunStatus::Succeeded,
            "failed" => RunStatus::Failed,
            "cancelled" => RunStatus::Cancelled,
            _ => return None,
        })
    }

    pub fn is_finished(self) -> bool {
        matches!(
            self,
            RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled
        )
    }
}

/// A step transition the orchestrator reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepEvent {
    Start,
    Done,
    Fail,
}

impl StepEvent {
    pub fn parse(s: &str) -> Option<StepEvent> {
        Some(match s {
            "start" => StepEvent::Start,
            "done" => StepEvent::Done,
            "fail" => StepEvent::Fail,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StepEvent::Start => "start",
            StepEvent::Done => "done",
            StepEvent::Fail => "fail",
        }
    }

    fn resulting_status(self) -> StepStatus {
        match self {
            StepEvent::Start => StepStatus::Running,
            StepEvent::Done => StepStatus::Done,
            StepEvent::Fail => StepStatus::Failed,
        }
    }
}

/// Where a step is, after its latest reported transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Running,
    Done,
    Failed,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Running => "running",
            StepStatus::Done => "done",
            StepStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<StepStatus> {
        Some(match s {
            "running" => StepStatus::Running,
            "done" => StepStatus::Done,
            "failed" => StepStatus::Failed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub id: RunId,
    pub workflow_name: String,
    pub workflow_path: Option<String>,
    pub project_path: Option<String>,
    pub params: Value,
    pub status: RunStatus,
    pub reason: Option<String>,
    pub summary: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    /// The trigger that started the run, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_snapshot: Option<String>,
    /// Placement state: `{flags?, focused?, caller?, notes?}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<Value>,
    /// How it's run, resolved when it was created.
    pub mode: Mode,
    /// The run this one resumes (`tome run resume`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<RunId>,
    /// The active step's custom status, kept apart from `status`. Unset
    /// when the active step has none; a finished run keeps its last one.
    pub custom_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub name: String,
    pub status: StepStatus,
    pub attempts: i32,
    pub message: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Free-form label set with `tome step status`.
    pub custom_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepHistory {
    pub id: i64,
    pub step: String,
    pub event: StepEvent,
    pub message: Option<String>,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub step: String,
    pub path: String,
    pub size: i64,
    pub tail: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Worktree {
    pub path: String,
    pub repo_path: Option<String>,
    pub branch: Option<String>,
    /// What the branch was made from (a branch name or commit).
    pub base: Option<String>,
    /// The worker it was made for, if any.
    pub worker: Option<String>,
    pub created_at: String,
}

/// A worktree to record.
#[derive(Debug)]
pub struct NewWorktree<'a> {
    pub path: &'a Path,
    pub repo_path: Option<&'a Path>,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub worker: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Session {
    #[serde(skip, default = "no_run")]
    pub run_id: RunId,
    pub name: String,
    pub role: String,
    pub backend: String,
    /// Which of the backend's servers it's on: `tmux -L <socket>` (`None` is
    /// the default server), herdr's socket path, or the Bulb app (`None` is
    /// Bulb's default, for sessions from before apps were recorded).
    pub socket: Option<String>,
    /// The backend's id for the workspace the session is in, when names
    /// aren't enough: a cmux workspace id, or the tome tmux session's id.
    pub handle: Option<String>,
    /// The backend's id for the session's own pane or tab: a tmux pane id
    /// (`%<n>`) or a cmux surface id. `None` for sessions from before these
    /// were recorded.
    pub pane: Option<String>,
    /// `tab`, `split` or `workspace`; `None` for sessions from before
    /// layouts (which had their own workspace).
    pub layout: Option<String>,
    pub harness: Option<String>,
    /// The resolved placement; `None` for sessions from before placements.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_at: Option<String>,
    pub created_at: String,
}

/// A session read back from its JSON (a hosted worker's) has no run here.
fn no_run() -> RunId {
    RunId::new(0)
}

pub struct NewRun<'a> {
    pub workflow_name: &'a str,
    pub workflow_path: Option<&'a Path>,
    pub project_path: Option<&'a Path>,
    pub params: &'a Map<String, Value>,
    /// `Running`, or `Queued` for a run waiting on a concurrency slot.
    pub status: RunStatus,
    /// What started it, for a triggered run.
    pub trigger: Option<&'a Value>,
    /// Its placement state (see [`Run::placement`]).
    pub placement: Option<&'a Value>,
    pub mode: Mode,
    /// The run it resumes.
    pub resumed_from: Option<RunId>,
}

#[derive(Debug, Default, Clone)]
pub struct RunFilter {
    pub status: Option<RunStatus>,
    pub workflow: Option<String>,
    pub project: Option<String>,
    pub limit: Option<usize>,
}

pub struct Store {
    conn: Connection,
    runs_dir: PathBuf,
}

pub fn now() -> NaiveDateTime {
    Utc::now().naive_utc()
}

pub fn fmt_ts(ts: NaiveDateTime) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// A step name as a safe log file stem.
pub fn log_file_stem(step: &str) -> String {
    let stem: String = step
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim().trim_start_matches('.').to_string();
    if stem.is_empty() {
        "step".into()
    } else {
        stem
    }
}

impl Store {
    /// Open (creating if needed) the database and apply pending migrations.
    pub fn open(db_path: &Path, runs_dir: &Path) -> anyhow::Result<Store> {
        // No file/network access from SQL: `tome query` is passed straight
        // through, and the daemon doesn't need DuckDB to touch other files.
        let config = Config::default().enable_external_access(false)?;
        let conn = Connection::open_with_flags(db_path, config)
            .with_context(|| format!("opening {}", db_path.display()))?;
        let mut store = Store {
            conn,
            runs_dir: runs_dir.to_path_buf(),
        };
        store.migrate()?;
        // The table is the truth; the mirror may be stale or missing.
        let _ = store.mirror_attachments();
        Ok(store)
    }

    #[cfg(test)]
    pub fn open_in_memory(runs_dir: &Path) -> anyhow::Result<Store> {
        let config = Config::default().enable_external_access(false)?;
        let conn = Connection::open_in_memory_with_flags(config)?;
        let mut store = Store {
            conn,
            runs_dir: runs_dir.to_path_buf(),
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn transaction(&mut self) -> duckdb::Result<duckdb::Transaction<'_>> {
        self.conn.transaction()
    }

    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }

    pub fn run_dir(&self, run_id: RunId) -> PathBuf {
        self.runs_dir.join(run_id.to_string())
    }

    pub fn log_path(&self, run_id: RunId, step: &str) -> PathBuf {
        self.run_dir(run_id)
            .join(format!("{}.log", log_file_stem(step)))
    }

    fn migrate(&mut self) -> anyhow::Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL)",
        )?;
        let current = self.schema_version()?;
        if current > MIGRATIONS.len() {
            anyhow::bail!(
                "database schema version {current} is newer than this tome supports ({}); upgrade tome",
                MIGRATIONS.len()
            );
        }
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
            let version = i + 1;
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("applying schema migration {version}"))?;
            tx.execute("DELETE FROM schema_version", [])?;
            tx.execute(
                "INSERT INTO schema_version VALUES (?)",
                params![version as i64],
            )?;
            tx.commit()?;
            eprintln!("tome daemon: migrated database schema to version {version}");
        }
        // Checkpoint, so a crash never leaves a migration in the WAL: DuckDB
        // can't replay an ALTER of a table whose id default is a sequence.
        if current < MIGRATIONS.len() {
            self.conn.execute_batch("CHECKPOINT")?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> anyhow::Result<usize> {
        let v: Option<i64> = self
            .conn
            .query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(v.unwrap_or(0) as usize)
    }

    // --- runs --------------------------------------------------------------

    /// Record a new run. `render` receives the allocated run id and returns
    /// the resolved workflow snapshot (so `{{run.id}}` can be substituted).
    pub fn create_run(
        &mut self,
        new: NewRun<'_>,
        render: impl FnOnce(RunId) -> String,
    ) -> anyhow::Result<Run> {
        let tx = self.conn.transaction()?;
        let id: RunId = tx.query_row("SELECT nextval('run_id_seq')", [], |r| r.get(0))?;
        let snapshot = render(id);
        tx.execute(
            "INSERT INTO runs (id, workflow_name, workflow_path, project_path, params, workflow_snapshot, status, created_at, trigger_cause, placement, mode, resumed_from)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                new.workflow_name,
                new.workflow_path.map(|p| p.display().to_string()),
                new.project_path.map(|p| p.display().to_string()),
                Value::Object(new.params.clone()).to_string(),
                snapshot,
                new.status.as_str(),
                now(),
                new.trigger.map(Value::to_string),
                new.placement.map(Value::to_string),
                new.mode.as_str(),
                new.resumed_from,
            ],
        )?;
        tx.commit()?;
        std::fs::create_dir_all(self.run_dir(id))?;
        Ok(self.get_run(id, true)?.expect("run just inserted"))
    }

    pub fn get_run(&self, id: RunId, with_snapshot: bool) -> anyhow::Result<Option<Run>> {
        let sql = format!("{} WHERE id = ?", run_select(with_snapshot));
        Ok(self
            .conn
            .query_row(&sql, params![id], |r| run_from_row(r, with_snapshot))
            .optional()?)
    }

    /// The run that resumes `id`, if one does. A run is resumed at most once.
    pub fn resumed_as(&self, id: RunId) -> anyhow::Result<Option<RunId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM runs WHERE resumed_from = ? ORDER BY id LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Record where the agent of `id`, a resumed run, should start.
    pub fn set_resume_start(&self, id: RunId, start: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE runs SET resume_start = ? WHERE id = ?",
            params![start, id],
        )?;
        Ok(())
    }

    /// Where the agent of `id` should start, if `tome run resume` was told.
    pub fn resume_start(&self, id: RunId) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT resume_start FROM runs WHERE id = ?",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn require_run(&self, id: RunId) -> CliResult<Run> {
        self.get_run(id, false)
            .map_err(|e| CliError::internal(format!("{e:#}")))?
            .ok_or_else(|| CliError::not_found(format!("no run with id {id}")))
    }

    pub fn list_runs(&self, filter: &RunFilter) -> anyhow::Result<Vec<Run>> {
        let mut sql = run_select(false);
        let mut clauses = Vec::new();
        let mut args: Vec<String> = Vec::new();
        if let Some(status) = filter.status {
            clauses.push("status = ?");
            args.push(status.as_str().into());
        }
        if let Some(wf) = &filter.workflow {
            clauses.push("workflow_name = ?");
            args.push(wf.clone());
        }
        if let Some(project) = &filter.project {
            clauses.push("project_path = ?");
            args.push(project.clone());
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(duckdb::params_from_iter(args.iter()), |r| {
            run_from_row(r, false)
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Runs that haven't finished (queued or running).
    pub fn in_progress_runs(&self) -> anyhow::Result<Vec<Run>> {
        let sql = format!(
            "{} WHERE status IN ('queued', 'running') ORDER BY id",
            run_select(false)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| run_from_row(r, false))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Finished runs whose `finished_at` is before `cutoff`, oldest first.
    pub fn finished_runs_before(&self, cutoff: NaiveDateTime) -> anyhow::Result<Vec<Run>> {
        let sql = format!(
            "{} WHERE status IN ('succeeded', 'failed', 'cancelled') AND finished_at < ? ORDER BY id",
            run_select(false)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![cutoff], |r| run_from_row(r, false))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Delete a run's rows from every table. Files on disk are the caller's
    /// job.
    pub fn delete_run(&mut self, id: RunId) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        for table in [
            "step_events",
            "steps",
            "logs",
            "worktrees",
            "sessions",
            "workers",
            "worker_groups",
            "worker_events",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE run_id = ?"),
                params![id],
            )?;
        }
        // The run's signal queue (see `triggers::signal_queue`).
        let signals = crate::triggers::signal_queue(id);
        for table in ["queue_messages WHERE queue", "queues WHERE name"] {
            tx.execute(&format!("DELETE FROM {table} = ?"), params![signals])?;
        }
        tx.execute("DELETE FROM runs WHERE id = ?", params![id])?;
        tx.commit()?;
        Ok(())
    }

    /// Move a run to a finished status. Errors if it's already finished.
    pub fn finish_run(
        &mut self,
        id: RunId,
        status: RunStatus,
        reason: Option<&str>,
        summary: Option<&str>,
    ) -> CliResult<Run> {
        if !status.is_finished() {
            return Err(CliError::invalid(format!(
                "`{}` is not a final run status",
                status.as_str()
            )));
        }
        let run = self.require_run(id)?;
        if run.status.is_finished() {
            return Err(CliError::invalid(format!(
                "run {id} has already finished ({})",
                run.status.as_str()
            )));
        }
        self.conn
            .execute(
                "UPDATE runs SET status = ?, reason = ?, summary = coalesce(?, summary), finished_at = ? WHERE id = ?",
                params![status.as_str(), reason, summary, now(), id],
            )
            .map_err(internal)?;
        self.conn
            .execute(
                "UPDATE sessions SET agent_status = NULL, blocked_at = NULL WHERE run_id = ?",
                params![id],
            )
            .map_err(internal)?;
        self.require_run(id)
    }

    /// Cancel an unfinished run: any step still running is failed with
    /// `reason`, then the run is marked `cancelled`.
    pub fn cancel_run(&mut self, id: RunId, reason: &str) -> CliResult<Run> {
        self.abort_run(id, RunStatus::Cancelled, reason, None)
    }

    /// End an unfinished run that didn't finish itself (cancelled, or failed
    /// because its orchestrator went away): workers still active are
    /// cancelled and steps still running are failed with `reason` first.
    pub fn abort_run(
        &mut self,
        id: RunId,
        status: RunStatus,
        reason: &str,
        summary: Option<&str>,
    ) -> CliResult<Run> {
        let run = self.require_run(id)?;
        if run.status.is_finished() {
            return Err(CliError::invalid(format!(
                "run {id} has already finished ({})",
                run.status.as_str()
            )));
        }
        self.end_active_workers(id, WorkerStatus::Cancelled, reason)?;
        for step in self.steps(id).map_err(internal_any)? {
            if step.status == StepStatus::Running {
                self.report_step(id, &step.name, StepEvent::Fail, Some(reason))?;
            }
        }
        self.finish_run(id, status, Some(reason), summary)
    }

    /// How many runs of a workflow have `status`.
    pub fn count_runs(&self, workflow: &str, status: RunStatus) -> anyhow::Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM runs WHERE workflow_name = ? AND status = ?",
            params![workflow, status.as_str()],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// The longest-waiting queued run of a workflow, with its snapshot.
    pub fn next_queued(&self, workflow: &str) -> anyhow::Result<Option<Run>> {
        let sql = format!(
            "{} WHERE workflow_name = ? AND status = 'queued' ORDER BY id LIMIT 1",
            run_select(true)
        );
        Ok(self
            .conn
            .query_row(&sql, params![workflow], |r| run_from_row(r, true))
            .optional()?)
    }

    /// Move a queued run to running.
    pub fn dequeue_run(&mut self, id: RunId) -> CliResult<Run> {
        let n = self
            .conn
            .execute(
                "UPDATE runs SET status = 'running' WHERE id = ? AND status = 'queued'",
                params![id],
            )
            .map_err(internal)?;
        if n == 0 {
            return Err(CliError::invalid(format!("run {id} isn't queued")));
        }
        Ok(self
            .get_run(id, true)
            .map_err(internal_any)?
            .expect("run exists"))
    }

    /// Replace a queued run's trigger cause. False if the run isn't queued
    /// (any more).
    pub fn set_queued_trigger(&mut self, id: RunId, cause: &Value) -> anyhow::Result<bool> {
        let n = self.conn.execute(
            "UPDATE runs SET trigger_cause = ? WHERE id = ? AND status = 'queued'",
            params![cause.to_string(), id],
        )?;
        Ok(n > 0)
    }

    /// Add a note to a run's placement state (once).
    pub fn add_run_note(&mut self, id: RunId, note: &str) -> anyhow::Result<()> {
        let current: Option<String> = self
            .conn
            .query_row(
                "SELECT placement FROM runs WHERE id = ?",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut placement: Value = current
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let notes = placement["notes"].as_array().cloned().unwrap_or_default();
        if notes.iter().any(|n| n.as_str() == Some(note)) {
            return Ok(());
        }
        let mut notes = notes;
        notes.push(Value::from(note));
        placement["notes"] = Value::Array(notes);
        self.conn.execute(
            "UPDATE runs SET placement = ? WHERE id = ?",
            params![placement.to_string(), id],
        )?;
        Ok(())
    }

    pub fn set_snapshot(&mut self, id: RunId, snapshot: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE runs SET workflow_snapshot = ? WHERE id = ?",
            params![snapshot, id],
        )?;
        Ok(())
    }

    // --- steps -------------------------------------------------------------

    /// The step a bare `tome step done|fail` refers to: the most recently
    /// started step that's still running.
    pub fn current_step(&self, run_id: RunId) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name FROM steps WHERE run_id = ? AND status = 'running' ORDER BY started_at DESC, name LIMIT 1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Record a step transition reported by the orchestrator.
    pub fn report_step(
        &mut self,
        run_id: RunId,
        step: &str,
        event: StepEvent,
        message: Option<&str>,
    ) -> CliResult<Step> {
        let step = step.trim();
        if step.is_empty() {
            return Err(CliError::invalid("step name must not be empty"));
        }
        let run = self.require_run(run_id)?;
        if run.status.is_finished() {
            return Err(CliError::invalid(format!(
                "run {run_id} has already finished ({})",
                run.status.as_str()
            )));
        }
        let ts = now();
        let tx = self.conn.transaction().map_err(internal)?;
        tx.execute(
            "INSERT INTO step_events (run_id, step, event, message, occurred_at) VALUES (?, ?, ?, ?, ?)",
            params![run_id, step, event.as_str(), message, ts],
        )
        .map_err(internal)?;
        let exists: bool = tx
            .query_row(
                "SELECT count(*) > 0 FROM steps WHERE run_id = ? AND name = ?",
                params![run_id, step],
                |r| r.get(0),
            )
            .map_err(internal)?;
        let status = event.resulting_status();
        match (exists, event) {
            (false, _) => {
                let finished = (event != StepEvent::Start).then_some(ts);
                tx.execute(
                    "INSERT INTO steps (run_id, name, status, attempts, message, started_at, finished_at) VALUES (?, ?, ?, 1, ?, ?, ?)",
                    params![run_id, step, status.as_str(), message, ts, finished],
                )
                .map_err(internal)?;
            }
            (true, StepEvent::Start) => {
                tx.execute(
                    "UPDATE steps SET status = ?, attempts = attempts + 1, message = ?, started_at = ?, finished_at = NULL
                     WHERE run_id = ? AND name = ?",
                    params![status.as_str(), message, ts, run_id, step],
                )
                .map_err(internal)?;
            }
            (true, _) => {
                tx.execute(
                    "UPDATE steps SET status = ?, message = ?, finished_at = ? WHERE run_id = ? AND name = ?",
                    params![status.as_str(), message, ts, run_id, step],
                )
                .map_err(internal)?;
            }
        }
        tx.commit().map_err(internal)?;
        self.follow_active_step(run_id).map_err(internal_any)?;
        let steps = self.steps(run_id).map_err(internal_any)?;
        Ok(steps
            .into_iter()
            .find(|s| s.name == step)
            .expect("step just written"))
    }

    /// Set a step's custom status: the named step, or else the running one.
    /// The label is free-form and kept exactly as given, case included. With
    /// no step running, it becomes the run's custom status directly.
    pub fn set_step_status(
        &mut self,
        run_id: RunId,
        step: Option<&str>,
        label: &str,
    ) -> CliResult<Step> {
        let label = label.trim();
        if label.is_empty() {
            return Err(CliError::invalid("status must not be empty"));
        }
        let run = self.require_run(run_id)?;
        if run.status.is_finished() {
            return Err(CliError::invalid(format!(
                "run {run_id} has already finished ({})",
                run.status.as_str()
            )));
        }
        let step = match step.map(str::trim).filter(|s| !s.is_empty()) {
            Some(step) => step.to_string(),
            None => self
                .current_step(run_id)
                .map_err(internal_any)?
                .ok_or_else(|| {
                    CliError::invalid(format!(
                        "run {run_id} has no running step; name the step with --step"
                    ))
                })?,
        };
        let changed = self
            .conn
            .execute(
                "UPDATE steps SET custom_status = ? WHERE run_id = ? AND name = ?",
                params![label, run_id, step],
            )
            .map_err(internal)?;
        if changed == 0 {
            return Err(CliError::not_found(format!(
                "run {run_id} has no step \"{step}\"; start it with `tome step start` first"
            )));
        }
        if !self.follow_active_step(run_id).map_err(internal_any)? {
            self.conn
                .execute(
                    "UPDATE runs SET custom_status = ? WHERE id = ?",
                    params![label, run_id],
                )
                .map_err(internal)?;
        }
        let steps = self.steps(run_id).map_err(internal_any)?;
        Ok(steps
            .into_iter()
            .find(|s| s.name == step)
            .expect("step just written"))
    }

    /// Point the run's custom status at its active step's (cleared if that
    /// step has none). With parallel steps running, the earliest started one
    /// is the parent or group, so its status wins. Returns false, changing
    /// nothing, when no step is running.
    fn follow_active_step(&self, run_id: RunId) -> anyhow::Result<bool> {
        let Some(label) = self
            .conn
            .query_row(
                "SELECT custom_status FROM steps WHERE run_id = ? AND status = 'running' ORDER BY started_at, name LIMIT 1",
                params![run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        self.conn.execute(
            "UPDATE runs SET custom_status = ? WHERE id = ?",
            params![label, run_id],
        )?;
        Ok(true)
    }

    pub fn steps(&self, run_id: RunId) -> anyhow::Result<Vec<Step>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, status, attempts, message, started_at, finished_at, custom_status FROM steps WHERE run_id = ?
             ORDER BY started_at NULLS LAST, name",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(Step {
                name: r.get(0)?,
                status: stored_enum(r, 1, StepStatus::parse)?,
                attempts: r.get(2)?,
                message: r.get(3)?,
                started_at: r.get::<_, Option<NaiveDateTime>>(4)?.map(fmt_ts),
                finished_at: r.get::<_, Option<NaiveDateTime>>(5)?.map(fmt_ts),
                custom_status: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn step_history(&self, run_id: RunId) -> anyhow::Result<Vec<StepHistory>> {
        let mut stmt =
            self.conn.prepare("SELECT id, step, event, message, occurred_at FROM step_events WHERE run_id = ? ORDER BY id")?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(StepHistory {
                id: r.get(0)?,
                step: r.get(1)?,
                event: stored_enum(r, 2, StepEvent::parse)?,
                message: r.get(3)?,
                occurred_at: fmt_ts(r.get(4)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // --- logs --------------------------------------------------------------

    /// Re-scan `~/.tome/runs/<run-id>/*.log`, refresh the index (path, size,
    /// tail excerpt) and return it.
    pub fn index_logs(&mut self, run_id: RunId) -> anyhow::Result<Vec<LogEntry>> {
        let dir = self.run_dir(run_id);
        let mut found = Vec::new();
        if let Ok(read) = std::fs::read_dir(&dir) {
            for entry in read.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "log") && path.is_file() {
                    let step = path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    found.push((step, path, size));
                }
            }
        }
        let ts = now();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM logs WHERE run_id = ?", params![run_id])?;
        for (step, path, size) in &found {
            tx.execute(
                "INSERT INTO logs (run_id, step, path, size, tail, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
                params![run_id, step, path.display().to_string(), *size as i64, read_tail(path, TAIL_LINES), ts],
            )?;
        }
        tx.commit()?;
        self.logs(run_id)
    }

    pub fn logs(&self, run_id: RunId) -> anyhow::Result<Vec<LogEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT step, path, size, tail, updated_at FROM logs WHERE run_id = ? ORDER BY step",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(LogEntry {
                step: r.get(0)?,
                path: r.get(1)?,
                size: r.get(2)?,
                tail: r.get(3)?,
                updated_at: fmt_ts(r.get(4)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // --- worktrees ---------------------------------------------------------

    pub fn add_worktree(&mut self, run_id: RunId, w: &NewWorktree<'_>) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO worktrees (run_id, path, repo_path, branch, base, worker, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                run_id,
                w.path.display().to_string(),
                w.repo_path.map(|p| p.display().to_string()),
                w.branch,
                w.base,
                w.worker,
                now()
            ],
        )?;
        Ok(())
    }

    pub fn worktrees(&self, run_id: RunId) -> anyhow::Result<Vec<Worktree>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, repo_path, branch, base, worker, created_at FROM worktrees WHERE run_id = ? ORDER BY created_at, path",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(Worktree {
                path: r.get(0)?,
                repo_path: r.get(1)?,
                branch: r.get(2)?,
                base: r.get(3)?,
                worker: r.get(4)?,
                created_at: fmt_ts(r.get(5)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

impl Store {
    // --- sessions ----------------------------------------------------------

    /// Record a session (its `created_at` is set to now).
    pub fn add_session(&mut self, s: &Session) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sessions (run_id, name, role, backend, socket, handle, pane, layout, harness, placement, agent_status, blocked_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                s.run_id,
                s.name,
                s.role,
                s.backend,
                s.socket,
                s.handle,
                s.pane,
                s.layout,
                s.harness,
                s.placement.as_ref().map(Value::to_string),
                s.agent_status,
                s.blocked_at,
                now()
            ],
        )?;
        Ok(())
    }

    pub fn sessions(&self, run_id: RunId) -> anyhow::Result<Vec<Session>> {
        self.query_sessions(
            "WHERE s.run_id = ? ORDER BY s.created_at, s.name",
            params![run_id],
        )
    }

    pub fn set_session_agent_status(
        &mut self,
        run_id: RunId,
        name: &str,
        status: Option<&str>,
        blocked_at: Option<&str>,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE sessions SET agent_status = ?, blocked_at = ? WHERE run_id = ? AND name = ?",
            params![status, blocked_at, run_id, name],
        )?;
        Ok(())
    }

    /// The main sessions (orchestrators and single runs' agents) and running
    /// workers' sessions of running runs.
    pub fn running_sessions(&self) -> anyhow::Result<Vec<Session>> {
        self.query_sessions("JOIN runs r ON r.id = s.run_id WHERE r.status = 'running' AND (s.role IN ('orchestrator', 'agent') OR s.name IN (SELECT session FROM workers WHERE status = 'running' AND session IS NOT NULL)) ORDER BY s.run_id, s.created_at", params![])
    }

    fn query_sessions(
        &self,
        rest: &str,
        args: &[&dyn duckdb::ToSql],
    ) -> anyhow::Result<Vec<Session>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT s.run_id, s.name, s.role, s.backend, s.socket, s.handle, s.pane, s.layout, s.harness, s.placement, s.created_at, s.agent_status, s.blocked_at FROM sessions s {rest}"))?;
        let rows = stmt.query_map(args, |r| {
            Ok(Session {
                run_id: r.get(0)?,
                name: r.get(1)?,
                role: r.get(2)?,
                backend: r.get(3)?,
                socket: r.get(4)?,
                handle: r.get(5)?,
                pane: r.get(6)?,
                layout: r.get(7)?,
                harness: r.get(8)?,
                placement: r
                    .get::<_, Option<String>>(9)?
                    .and_then(|p| serde_json::from_str(&p).ok()),
                created_at: fmt_ts(r.get(10)?),
                agent_status: r.get(11)?,
                blocked_at: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn internal(e: duckdb::Error) -> CliError {
    CliError::internal(format!("database error: {e}"))
}

fn internal_any(e: anyhow::Error) -> CliError {
    CliError::internal(format!("{e:#}"))
}

/// A built-in state stored as text in column `idx`. One this build doesn't
/// know is a decoding error rather than a guess.
pub(crate) fn stored_enum<T>(
    r: &Row<'_>,
    idx: usize,
    parse: fn(&str) -> Option<T>,
) -> duckdb::Result<T> {
    let s: String = r.get(idx)?;
    parse(&s).ok_or_else(|| {
        duckdb::Error::FromSqlConversionFailure(
            idx,
            duckdb::types::Type::Text,
            format!("unknown stored state `{s}`").into(),
        )
    })
}

fn run_select(with_snapshot: bool) -> String {
    format!(
        "SELECT id, workflow_name, workflow_path, project_path, params, status, reason, summary, created_at, finished_at, trigger_cause, placement, mode, resumed_from, custom_status{} FROM runs",
        if with_snapshot { ", workflow_snapshot" } else { "" }
    )
}

fn run_from_row(r: &Row<'_>, with_snapshot: bool) -> duckdb::Result<Run> {
    let params: String = r.get(4)?;
    Ok(Run {
        id: r.get(0)?,
        workflow_name: r.get(1)?,
        workflow_path: r.get(2)?,
        project_path: r.get(3)?,
        params: serde_json::from_str(&params).unwrap_or(Value::Null),
        status: stored_enum(r, 5, RunStatus::parse)?,
        reason: r.get(6)?,
        summary: r.get(7)?,
        created_at: fmt_ts(r.get(8)?),
        finished_at: r.get::<_, Option<NaiveDateTime>>(9)?.map(fmt_ts),
        trigger: r
            .get::<_, Option<String>>(10)?
            .and_then(|t| serde_json::from_str(&t).ok()),
        placement: r
            .get::<_, Option<String>>(11)?
            .and_then(|t| serde_json::from_str(&t).ok()),
        // Runs from before modes were orchestrated.
        mode: r
            .get::<_, Option<String>>(12)?
            .and_then(|m| Mode::parse(&m))
            .unwrap_or(Mode::Orchestrated),
        resumed_from: r.get(13)?,
        custom_status: r.get(14)?,
        workflow_snapshot: if with_snapshot { r.get(15)? } else { None },
    })
}

/// The last `lines` lines of a file, reading at most `TAIL_BYTES` from its end.
pub fn read_tail(path: &Path, lines: usize) -> String {
    read_tail_bytes(path, lines, TAIL_BYTES)
}

pub fn read_tail_bytes(path: &Path, lines: usize, max_bytes: u64) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    // If we started mid-file, drop the (probably partial) first line.
    let text = if start > 0 {
        text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
    } else {
        &text
    };
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory(&dir.path().join("runs")).unwrap();
        (dir, store)
    }

    pub fn new_run(store: &mut Store, name: &str) -> Run {
        let params = json!({"base": "main"}).as_object().unwrap().clone();
        store
            .create_run(
                NewRun {
                    workflow_name: name,
                    workflow_path: None,
                    project_path: Some(Path::new("/proj")),
                    params: &params,
                    status: RunStatus::Running,
                    trigger: None,
                    placement: None,
                    mode: Mode::Orchestrated,
                    resumed_from: None,
                },
                |id| format!("snapshot for run {id}"),
            )
            .unwrap()
    }

    #[test]
    fn migrations_apply_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.duckdb");
        let runs = dir.path().join("runs");
        {
            let store = Store::open(&db, &runs).unwrap();
            assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        }
        // Reopening doesn't re-apply (which would fail on CREATE TABLE).
        let store = Store::open(&db, &runs).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
    }

    #[test]
    fn refuses_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.duckdb");
        let runs = dir.path().join("runs");
        {
            let store = Store::open(&db, &runs).unwrap();
            store
                .conn
                .execute("UPDATE schema_version SET version = 999", [])
                .unwrap();
        }
        let err = Store::open(&db, &runs).err().unwrap();
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn run_snapshot_uses_allocated_id() {
        let (_d, mut store) = store();
        let a = new_run(&mut store, "wf");
        let b = new_run(&mut store, "wf");
        assert!(b.id > a.id);
        assert_eq!(
            b.workflow_snapshot.as_deref(),
            Some(format!("snapshot for run {}", b.id).as_str())
        );
        assert_eq!(b.status, RunStatus::Running);
        assert_eq!(b.params["base"], "main");
        assert_eq!(b.project_path.as_deref(), Some("/proj"));
        assert!(store.run_dir(b.id).is_dir());
    }

    #[test]
    fn custom_status_follows_the_active_step() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        let status = |store: &Store| store.require_run(run.id).unwrap().custom_status;
        assert_eq!(status(&store), None);

        store
            .report_step(run.id, "Plan", StepEvent::Start, None)
            .unwrap();
        let plan = store.set_step_status(run.id, None, "Todo").unwrap();
        assert_eq!(plan.custom_status.as_deref(), Some("Todo"));
        assert_eq!(status(&store).as_deref(), Some("Todo"));
        // Nothing running: the last status stays.
        store
            .report_step(run.id, "Plan", StepEvent::Done, None)
            .unwrap();
        assert_eq!(status(&store).as_deref(), Some("Todo"));

        // A parent with parallel children: the parent's status wins.
        store
            .report_step(run.id, "Build", StepEvent::Start, None)
            .unwrap();
        // A step without a status clears the run's.
        assert_eq!(status(&store), None);
        store.set_step_status(run.id, None, "InProgress").unwrap();
        store
            .report_step(run.id, "Other", StepEvent::Start, None)
            .unwrap();
        store
            .report_step(run.id, "Part", StepEvent::Start, None)
            .unwrap();
        store
            .set_step_status(run.id, Some("Part"), "Elsewhere")
            .unwrap();
        assert_eq!(status(&store).as_deref(), Some("InProgress"));
        store
            .report_step(run.id, "Build", StepEvent::Done, None)
            .unwrap();
        // Now "Other" is the earliest running step and has no status.
        assert_eq!(status(&store), None);
        store
            .report_step(run.id, "Other", StepEvent::Done, None)
            .unwrap();
        store
            .report_step(run.id, "Part", StepEvent::Done, None)
            .unwrap();

        // With nothing running, a status goes straight to the run.
        store.set_step_status(run.id, Some("Plan"), "Done").unwrap();
        assert_eq!(status(&store).as_deref(), Some("Done"));
        assert!(store.set_step_status(run.id, None, "x").is_err());
        assert!(store.set_step_status(run.id, Some("Nope"), "x").is_err());
        assert!(store.set_step_status(run.id, Some("Plan"), " ").is_err());

        store
            .finish_run(run.id, RunStatus::Failed, Some("x"), None)
            .unwrap();
        let run = store.require_run(run.id).unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.custom_status.as_deref(), Some("Done"));
    }

    #[test]
    fn step_status_and_history() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        store
            .report_step(run.id, "Implement", StepEvent::Start, None)
            .unwrap();
        store
            .report_step(run.id, "Implement", StepEvent::Done, Some("ok"))
            .unwrap();
        store
            .report_step(run.id, "Review", StepEvent::Start, None)
            .unwrap();
        store
            .report_step(run.id, "Review", StepEvent::Fail, Some("changes requested"))
            .unwrap();
        let again = store
            .report_step(run.id, "Implement", StepEvent::Start, None)
            .unwrap();
        assert_eq!(again.attempts, 2);
        assert_eq!(again.status, StepStatus::Running);
        assert!(again.finished_at.is_none());

        let steps = store.steps(run.id).unwrap();
        let review = steps.iter().find(|s| s.name == "Review").unwrap();
        assert_eq!(review.status, StepStatus::Failed);
        assert_eq!(review.message.as_deref(), Some("changes requested"));

        let history = store.step_history(run.id).unwrap();
        let events: Vec<_> = history
            .iter()
            .map(|h| format!("{}:{}", h.step, h.event.as_str()))
            .collect();
        assert_eq!(
            events,
            [
                "Implement:start",
                "Implement:done",
                "Review:start",
                "Review:fail",
                "Implement:start"
            ]
        );
    }

    #[test]
    fn finishing_is_final() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        let done = store
            .finish_run(run.id, RunStatus::Succeeded, None, Some("all good"))
            .unwrap();
        assert_eq!(done.status, RunStatus::Succeeded);
        assert!(done.finished_at.is_some());
        assert!(store
            .finish_run(run.id, RunStatus::Failed, None, None)
            .is_err());
        assert!(store
            .report_step(run.id, "x", StepEvent::Start, None)
            .is_err());
        assert_eq!(
            store
                .finish_run(RunId::new(999), RunStatus::Failed, None, None)
                .unwrap_err()
                .kind,
            crate::output::ErrorKind::NotFound
        );
    }

    #[test]
    fn cancel_fails_running_steps() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        store
            .report_step(run.id, "Build", StepEvent::Start, None)
            .unwrap();
        store
            .report_step(run.id, "Build", StepEvent::Done, None)
            .unwrap();
        store
            .report_step(run.id, "Test", StepEvent::Start, None)
            .unwrap();
        assert_eq!(store.current_step(run.id).unwrap().as_deref(), Some("Test"));
        let done = store.cancel_run(run.id, "user_cancelled").unwrap();
        assert_eq!(done.status, RunStatus::Cancelled);
        assert_eq!(done.reason.as_deref(), Some("user_cancelled"));
        let steps = store.steps(run.id).unwrap();
        assert_eq!(
            steps.iter().map(|s| s.status.as_str()).collect::<Vec<_>>(),
            ["done", "failed"]
        );
        assert!(store.current_step(run.id).unwrap().is_none());
        assert!(store.cancel_run(run.id, "again").is_err());
    }

    #[test]
    fn built_in_states_round_trip_their_stored_names() {
        for s in [StepStatus::Running, StepStatus::Done, StepStatus::Failed] {
            assert_eq!(StepStatus::parse(s.as_str()), Some(s));
            assert_eq!(json!(s), json!(s.as_str()));
        }
        for e in [StepEvent::Start, StepEvent::Done, StepEvent::Fail] {
            assert_eq!(StepEvent::parse(e.as_str()), Some(e));
            assert_eq!(json!(e), json!(e.as_str()));
        }
        for d in [
            DeliveryState::Pending,
            DeliveryState::Claimed,
            DeliveryState::Done,
            DeliveryState::Failed,
            DeliveryState::Dropped,
        ] {
            assert_eq!(DeliveryState::parse(d.as_str()), Some(d));
            assert_eq!(json!(d), json!(d.as_str()));
        }
        assert_eq!(StepStatus::parse("paused"), None);
    }

    #[test]
    fn unknown_stored_state_is_a_decoding_error() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        store
            .report_step(run.id, "Build", StepEvent::Start, None)
            .unwrap();
        store
            .conn
            .execute("UPDATE steps SET status = 'paused'", [])
            .unwrap();
        let err = store.steps(run.id).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown stored state `paused`"),
            "{err:#}"
        );
        store
            .conn
            .execute("UPDATE step_events SET event = 'skip'", [])
            .unwrap();
        assert!(store.step_history(run.id).is_err());
        store
            .conn
            .execute("UPDATE runs SET status = 'zombie'", [])
            .unwrap();
        assert!(store.get_run(run.id, false).is_err());
    }

    #[test]
    fn list_filters() {
        let (_d, mut store) = store();
        let a = new_run(&mut store, "alpha");
        new_run(&mut store, "beta");
        store
            .finish_run(a.id, RunStatus::Failed, Some("boom"), None)
            .unwrap();
        assert_eq!(store.list_runs(&RunFilter::default()).unwrap().len(), 2);
        let failed = store
            .list_runs(&RunFilter {
                status: Some(RunStatus::Failed),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].reason.as_deref(), Some("boom"));
        let beta = store
            .list_runs(&RunFilter {
                workflow: Some("beta".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(beta[0].workflow_name, "beta");
        let elsewhere = store
            .list_runs(&RunFilter {
                project: Some("/nowhere".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(elsewhere.is_empty());
        let here = store
            .list_runs(&RunFilter {
                project: Some("/proj".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(here.len(), 2);
        assert_eq!(store.in_progress_runs().unwrap().len(), 1);
    }

    #[test]
    fn indexes_log_files() {
        let (_d, mut store) = store();
        let run = new_run(&mut store, "wf");
        let path = store.log_path(run.id, "Implement / build");
        assert!(path.ends_with("Implement _ build.log"));
        let content: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &content).unwrap();
        let logs = store.index_logs(run.id).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].size, content.len() as i64);
        assert!(logs[0].tail.starts_with("line 31\n"));
        assert!(logs[0].tail.ends_with("line 50"));

        std::fs::remove_file(&path).unwrap();
        assert!(store.index_logs(run.id).unwrap().is_empty());
    }

    #[test]
    fn tail_drops_partial_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        std::fs::write(&path, "aaaaaaaaaa\nbb\ncc\n").unwrap();
        assert_eq!(read_tail_bytes(&path, 10, 8), "bb\ncc");
        assert_eq!(read_tail_bytes(&path, 1, 1000), "cc");
    }
}
