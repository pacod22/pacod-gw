//! Leases and runs of the batch jobs the analytics service executes (concept section 13.3).

use jiff::Timestamp;
use serde::Serialize;
use sqlx::Row as _;

use super::{Store, StoreError};

/// What the core knows about a job.
#[derive(Debug, Clone, Default)]
pub struct JobState {
    pub holder: String,
    pub lease_until: Option<Timestamp>,
    pub last_started_at: Option<Timestamp>,
    pub run_requested: bool,
    /// The models a pending request names; `None` asks for every model.
    pub run_models: Option<Vec<String>>,
    pub current_run: Option<String>,
}

/// One run of a job.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct JobRun {
    pub id: String,
    pub job: String,
    /// `schedule`, `manual`, `activation` (a model was activated or waits for its price),
    /// `import`, `file` (the models file was read) or `upload`. Runs of earlier releases also
    /// show `page` and `retry`.
    pub trigger: String,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// Absent while the run is in progress.
    pub ok: Option<bool>,
    pub message: String,
    /// Per-model results and counts.
    pub result: serde_json::Value,
    /// The models the run covers, by object id. Absent when it covers all of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

fn run_of(r: &sqlx::postgres::PgRow) -> Result<JobRun, sqlx::Error> {
    Ok(JobRun {
        id: r.try_get("id")?,
        job: r.try_get("job")?,
        trigger: r.try_get("trigger")?,
        started_at: r.try_get("started_at").map(crate::db_time::from_pg)?,
        finished_at: r.try_get("finished_at").map(crate::db_time::from_pg)?,
        ok: r.try_get("ok")?,
        message: r.try_get("message")?,
        result: r.try_get("result")?,
        models: r.try_get("models")?,
    })
}

impl Store {
    pub async fn job_state(&self, name: &str) -> Result<JobState, StoreError> {
        let row = sqlx::query(
            "SELECT holder, lease_until, last_started_at, run_requested, run_models, current_run
             FROM jobs WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await?;
        Ok(match row {
            None => JobState::default(),
            Some(r) => JobState {
                holder: r.try_get("holder")?,
                lease_until: r.try_get("lease_until").map(crate::db_time::from_pg)?,
                last_started_at: r.try_get("last_started_at").map(crate::db_time::from_pg)?,
                run_requested: r.try_get("run_requested")?,
                run_models: r.try_get("run_models")?,
                current_run: r.try_get("current_run")?,
            },
        })
    }

    /// Records that a job started, without a run: for the rollups, which run every few
    /// minutes and leave nothing worth a record.
    pub async fn job_touch(&self, name: &str) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO jobs (name, last_started_at) VALUES ($1, now())
             ON CONFLICT (name) DO UPDATE SET last_started_at = now()",
        )
        .bind(name)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Asks for a run as soon as an analytics instance next takes the lease.
    pub async fn job_request_run(&self, name: &str) -> Result<(), StoreError> {
        // A full run covers whatever single models were asked for.
        sqlx::query(
            "INSERT INTO jobs (name, run_requested) VALUES ($1, true)
             ON CONFLICT (name) DO UPDATE SET run_requested = true, run_models = NULL",
        )
        .bind(name)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Asks for a run that covers only `models`. Requests add up until a run starts; a pending
    /// request for a full run already covers them.
    pub async fn job_request_run_for(&self, name: &str, models: &[String]) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO jobs (name, run_requested, run_models) VALUES ($1, true, $2)
             ON CONFLICT (name) DO UPDATE SET
               run_models = CASE
                 WHEN jobs.run_requested AND jobs.run_models IS NULL THEN NULL
                 WHEN jobs.run_requested THEN ARRAY(SELECT DISTINCT m FROM unnest(jobs.run_models || $2) AS m ORDER BY m)
                 ELSE $2 END,
               run_requested = true",
        )
        .bind(name)
        .bind(models)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Takes or renews the lease for `holder`. Returns false when another holder has it.
    pub async fn job_lease(&self, name: &str, holder: &str, ttl_seconds: u32) -> Result<bool, StoreError> {
        let taken = sqlx::query(
            "INSERT INTO jobs (name, holder, lease_until) VALUES ($1, $2, now() + make_interval(secs => $3))
             ON CONFLICT (name) DO UPDATE SET holder = $2, lease_until = now() + make_interval(secs => $3)
             WHERE jobs.holder = $2 OR jobs.holder = '' OR jobs.lease_until IS NULL OR jobs.lease_until < now()",
        )
        .bind(name)
        .bind(holder)
        .bind(f64::from(ttl_seconds))
        .execute(self.pool())
        .await?
        .rows_affected();
        Ok(taken == 1)
    }

    /// Records the start of a run and clears a pending request. `models` limits the run to
    /// those models; such a run does not count for the schedule.
    pub async fn job_start_run(
        &self,
        name: &str,
        run_id: &str,
        trigger: &str,
        models: Option<&[String]>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("INSERT INTO job_runs (id, job, trigger, started_at, models) VALUES ($1, $2, $3, now(), $4)")
            .bind(run_id)
            .bind(name)
            .bind(trigger)
            .bind(models)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO jobs (name, last_started_at, run_requested, current_run)
             VALUES ($1, CASE WHEN $3 THEN now() END, false, $2)
             ON CONFLICT (name) DO UPDATE SET
               last_started_at = CASE WHEN $3 THEN now() ELSE jobs.last_started_at END,
               run_requested = false, run_models = NULL, current_run = $2",
        )
        .bind(name)
        .bind(run_id)
        .bind(models.is_none())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records the end of a run. Returns false when the run is unknown or already finished.
    pub async fn job_finish_run(
        &self,
        run_id: &str,
        ok: bool,
        message: &str,
        result: &serde_json::Value,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool().begin().await?;
        let done = sqlx::query(
            "UPDATE job_runs SET finished_at = now(), ok = $2, message = $3, result = $4
             WHERE id = $1 AND finished_at IS NULL",
        )
        .bind(run_id)
        .bind(ok)
        .bind(message)
        .bind(result)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE jobs SET current_run = NULL, holder = '', lease_until = NULL WHERE current_run = $1")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done == 1)
    }

    pub async fn job_run(&self, run_id: &str) -> Result<Option<JobRun>, StoreError> {
        let row = sqlx::query("SELECT * FROM job_runs WHERE id = $1").bind(run_id).fetch_optional(self.pool()).await?;
        Ok(row.as_ref().map(run_of).transpose()?)
    }

    /// The runs of a job, newest first.
    pub async fn job_runs(&self, name: &str, limit: i64) -> Result<Vec<JobRun>, StoreError> {
        self.job_runs_of(&[name], limit).await
    }

    /// The runs of several jobs together, newest first.
    pub async fn job_runs_of(&self, names: &[&str], limit: i64) -> Result<Vec<JobRun>, StoreError> {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        let rows = sqlx::query("SELECT * FROM job_runs WHERE job = ANY($1) ORDER BY started_at DESC LIMIT $2")
            .bind(&names)
            .bind(limit)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(run_of).collect::<Result<_, _>>()?)
    }

    /// The last finished run of a job.
    pub async fn job_last_succeeded(&self, name: &str) -> Result<Option<Timestamp>, StoreError> {
        // A run that was skipped read nothing, so it is no success: counted as one, it would keep
        // the alert on a sync that has stopped from ever firing.
        Ok(crate::db_time::from_pg(
            sqlx::query_scalar(
                "SELECT max(finished_at) FROM job_runs WHERE job = $1 AND ok AND NOT result ? 'skipped'",
            )
            .bind(name)
            .fetch_one(self.pool())
            .await?,
        ))
    }

    pub async fn job_last_finished(&self, name: &str) -> Result<Option<JobRun>, StoreError> {
        let row = sqlx::query(
            "SELECT * FROM job_runs WHERE job = $1 AND finished_at IS NOT NULL ORDER BY started_at DESC LIMIT 1",
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(run_of).transpose()?)
    }
}
