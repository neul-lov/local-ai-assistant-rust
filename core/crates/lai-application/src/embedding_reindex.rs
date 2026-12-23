//! Phase 8.5: resumable, cancellable batch (re)embedding of long-term memories.
//!
//! The job walks the searchable memories in id order and embeds those without an up-to-date vector
//! of the current model (all of them with `force`). Progress (`cursor` = last memory id handled,
//! counts, status) is persisted after every batch, so a job interrupted by a core restart resumes
//! where it stopped ([`EmbeddingReindexer::resume`]); re-running a batch is harmless (upserts, and
//! up-to-date vectors are skipped).
//!
//! The job yields: it pauses while a chat generation runs, while the system governor reports
//! CONSTRAINED or CRITICAL, and while the model budget is taken by the chat model (the embedding
//! worker's reservation is denied); it continues by itself when the condition clears.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use tokio::sync::{watch, Notify};
use uuid::Uuid;

use lai_contracts::base::Timestamp;
use lai_contracts::components::embeddings::{
    content_sha256, EmbeddingIndexStore, EmbeddingReindexJob, EmbeddingsStatus, ReindexJobStatus,
};
use lai_contracts::components::governor::PressureLevel;
use lai_contracts::components::memory::EmbeddingProvider;
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};

use crate::embedding::{EmbeddingService, FlagSource, PressureSource};
use crate::memory_manager::pack_normalized;

#[derive(Clone, Debug)]
pub struct ReindexConfig {
    /// Memories per batch (and per persisted progress step).
    pub batch_size: i64,
    /// How often a paused job re-checks its conditions.
    pub pause_poll: Duration,
    /// Consecutive failed batches before the job fails.
    pub max_failed_batches: u32,
}

impl Default for ReindexConfig {
    fn default() -> Self {
        Self {
            batch_size: 16,
            pause_poll: Duration::from_secs(2),
            max_failed_batches: 3,
        }
    }
}

struct Run {
    job_id: Uuid,
    cancel: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

pub struct EmbeddingReindexer {
    me: Weak<EmbeddingReindexer>,
    service: Arc<EmbeddingService>,
    store: Arc<dyn EmbeddingIndexStore>,
    generation_busy: FlagSource,
    pressure: PressureSource,
    config: ReindexConfig,
    /// Serializes job transitions (`start`, `resume`, `catch_up`, `cancel`, `shutdown`): without
    /// it two callers could both see `run` empty across the awaits before `spawn` and start two
    /// jobs, the later one overwriting the earlier one's tracking slot.
    transition: tokio::sync::Mutex<()>,
    run: Mutex<Option<Run>>,
    job: Mutex<Option<EmbeddingReindexJob>>,
    /// Bumped whenever a run ends (tests and status waiters).
    finished: watch::Sender<u64>,
    /// Set by [`EmbeddingReindexer::shutdown`]: stop without marking the job cancelled.
    shutting_down: AtomicBool,
}

impl EmbeddingReindexer {
    pub fn new(
        service: Arc<EmbeddingService>,
        store: Arc<dyn EmbeddingIndexStore>,
        generation_busy: FlagSource,
        pressure: PressureSource,
        config: ReindexConfig,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| EmbeddingReindexer {
            me: me.clone(),
            service,
            store,
            generation_busy,
            pressure,
            config,
            transition: tokio::sync::Mutex::new(()),
            run: Mutex::new(None),
            job: Mutex::new(None),
            finished: watch::channel(0).0,
            shutting_down: AtomicBool::new(false),
        })
    }

    fn run_slot(&self) -> MutexGuard<'_, Option<Run>> {
        self.run.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn job_slot(&self) -> MutexGuard<'_, Option<EmbeddingReindexJob>> {
        self.job.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn running(&self) -> bool {
        self.run_slot().is_some()
    }

    /// The running job, else the most recent persisted one.
    pub async fn current(&self) -> LaiResult<Option<EmbeddingReindexJob>> {
        if let Some(job) = self.job_slot().clone() {
            return Ok(Some(job));
        }
        Ok(self.store.latest_job().await?.map(|(job, _)| job))
    }

    /// Start a job (or return the one already running).
    pub async fn start(&self, force: bool) -> LaiResult<EmbeddingReindexJob> {
        let _transition = self.transition.lock().await;
        self.start_locked(force).await
    }

    /// [`Self::start`] with the transition lock already held.
    async fn start_locked(&self, force: bool) -> LaiResult<EmbeddingReindexJob> {
        if let Some(job) = self.running_job() {
            return Ok(job);
        }
        if !self.service.enabled() {
            return Err(LaiError::conflict("embeddings are switched off")
                .detail("setting", "memory.embeddings_enabled"));
        }
        let Some(model) = self.service.resolved_model() else {
            return Err(
                LaiError::not_found("no embedding model matches the setting")
                    .detail("model_id", self.service.model_id_setting()),
            );
        };
        // Vectors of other models are never read again: drop them (a model change re-embeds).
        let purged = self.store.purge_other_models(&model.id).await?;
        if purged > 0 {
            log::info!(
                "embedding.reindex_purged rows={purged} keep_model={}",
                model.id
            );
        }
        let coverage = self.store.coverage(&model.id, model.dimensions).await?;
        let now = Timestamp::now();
        let job = EmbeddingReindexJob {
            id: Uuid::new_v4(),
            model_id: model.id.clone(),
            status: ReindexJobStatus::Running,
            total: if force {
                coverage.eligible
            } else {
                coverage.stale
            },
            done: 0,
            failed: 0,
            force,
            pause_reason: None,
            error: None,
            started_at: now.clone(),
            updated_at: now,
            finished_at: None,
        };
        self.store.save_job(&job, 0).await?;
        log::info!(
            "embedding.reindex_start job={} model={} total={} force={force}",
            job.id,
            job.model_id,
            job.total
        );
        self.spawn(job.clone(), 0);
        Ok(job)
    }

    /// Resume a job a previous core left running or paused. Returns it when resumed.
    pub async fn resume(&self) -> LaiResult<Option<EmbeddingReindexJob>> {
        let _transition = self.transition.lock().await;
        self.resume_locked().await
    }

    /// [`Self::resume`] with the transition lock already held.
    async fn resume_locked(&self) -> LaiResult<Option<EmbeddingReindexJob>> {
        if self.running() {
            return Ok(self.running_job());
        }
        let Some((mut job, cursor)) = self.store.latest_job().await? else {
            return Ok(None);
        };
        if !matches!(
            job.status,
            ReindexJobStatus::Running | ReindexJobStatus::Paused
        ) {
            return Ok(None);
        }
        job.status = ReindexJobStatus::Running;
        job.pause_reason = None;
        job.updated_at = Timestamp::now();
        self.store.save_job(&job, cursor).await?;
        log::info!(
            "embedding.reindex_resume job={} cursor={cursor} done={}/{}",
            job.id,
            job.done,
            job.total
        );
        self.spawn(job.clone(), cursor);
        Ok(Some(job))
    }

    /// Cancel the running job (or a persisted unfinished one). Returns the job, cancelled.
    pub async fn cancel(&self) -> LaiResult<Option<EmbeddingReindexJob>> {
        let _transition = self.transition.lock().await;
        let running = {
            let slot = self.run_slot();
            slot.as_ref().map(|r| (r.cancel.clone(), r.wake.clone()))
        };
        if let Some((cancel, wake)) = running {
            cancel.store(true, Ordering::SeqCst);
            wake.notify_waiters();
            self.wait_idle().await;
            return self.current().await;
        }
        let Some((mut job, cursor)) = self.store.latest_job().await? else {
            return Ok(None);
        };
        if matches!(
            job.status,
            ReindexJobStatus::Running | ReindexJobStatus::Paused
        ) {
            let now = Timestamp::now();
            job.status = ReindexJobStatus::Cancelled;
            job.pause_reason = None;
            job.updated_at = now.clone();
            job.finished_at = Some(now);
            self.store.save_job(&job, cursor).await?;
        }
        Ok(Some(job))
    }

    /// Wait until no job runs.
    pub async fn wait_idle(&self) {
        let mut rx = self.finished.subscribe();
        while self.running() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Stop the running job without changing its persisted status (core shutdown): it resumes on
    /// the next start.
    pub async fn shutdown(&self) {
        let _transition = self.transition.lock().await;
        let running = {
            let slot = self.run_slot();
            slot.as_ref().map(|r| r.wake.clone())
        };
        if let Some(wake) = running {
            if let Some(run) = self.run_slot().as_ref() {
                run.cancel.store(true, Ordering::SeqCst);
            }
            // Mark: a shutdown, not a user cancel.
            self.shutting_down.store(true, Ordering::SeqCst);
            wake.notify_waiters();
            self.wait_idle().await;
        }
    }

    fn running_job(&self) -> Option<EmbeddingReindexJob> {
        if self.run_slot().is_some() {
            self.job_slot().clone()
        } else {
            None
        }
    }

    fn spawn(&self, job: EmbeddingReindexJob, cursor: i64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        *self.run_slot() = Some(Run {
            job_id: job.id,
            cancel: cancel.clone(),
            wake: wake.clone(),
        });
        *self.job_slot() = Some(job.clone());
        let me = self.me.clone();
        let job_id = job.id;
        tokio::spawn(async move {
            let Some(this) = me.upgrade() else { return };
            this.execute(job, cursor, cancel, wake).await;
            this.finish_run(job_id);
        });
    }

    /// Frees the run slot for a finished job and wakes waiters. Only the job that still owns the
    /// slot clears it, so a finishing job can never drop the tracking of a newer one.
    fn finish_run(&self, job_id: Uuid) {
        {
            let mut slot = self.run_slot();
            if slot.as_ref().is_some_and(|run| run.job_id == job_id) {
                *slot = None;
            }
        }
        self.finished.send_modify(|n| *n += 1);
    }

    async fn save(&self, job: &mut EmbeddingReindexJob, cursor: i64) {
        job.updated_at = Timestamp::now();
        job.total = job.total.max(job.done + job.failed);
        *self.job_slot() = Some(job.clone());
        if let Err(err) = self.store.save_job(job, cursor).await {
            log::error!("embedding.reindex_save_failed job={} error={err}", job.id);
        }
    }

    /// Why the job must wait right now, if it must.
    fn pause_reason(&self, job: &EmbeddingReindexJob) -> Option<String> {
        if !self.service.enabled() {
            return Some("embeddings are switched off".into());
        }
        match self.service.resolved_model() {
            None => return Some("no embedding model matches the setting".into()),
            Some(model) if model.id != job.model_id => return None, // handled by the caller
            Some(_) => {}
        }
        if (self.generation_busy)() {
            return Some("a chat generation is running".into());
        }
        let level = (self.pressure)();
        if level >= PressureLevel::Constrained {
            return Some(format!("system pressure is {}", level.as_str()));
        }
        None
    }

    async fn sleep_or_wake(&self, wake: &Notify) {
        let _ = tokio::time::timeout(self.config.pause_poll, wake.notified()).await;
    }

    async fn execute(
        &self,
        mut job: EmbeddingReindexJob,
        mut cursor: i64,
        cancel: Arc<AtomicBool>,
        wake: Arc<Notify>,
    ) {
        let mut failed_batches = 0u32;
        loop {
            if cancel.load(Ordering::SeqCst) {
                if self.shutting_down.load(Ordering::SeqCst) {
                    // Persisted as it is: resumed by the next core.
                    self.save(&mut job, cursor).await;
                } else {
                    let now = Timestamp::now();
                    job.status = ReindexJobStatus::Cancelled;
                    job.pause_reason = None;
                    job.finished_at = Some(now);
                    self.save(&mut job, cursor).await;
                    log::info!(
                        "embedding.reindex_cancelled job={} done={}",
                        job.id,
                        job.done
                    );
                }
                return;
            }
            if let Some(reason) = self.pause_reason(&job) {
                if job.status != ReindexJobStatus::Paused
                    || job.pause_reason.as_deref() != Some(&reason)
                {
                    job.status = ReindexJobStatus::Paused;
                    job.pause_reason = Some(reason);
                    self.save(&mut job, cursor).await;
                }
                self.sleep_or_wake(&wake).await;
                continue;
            }
            let Some(model) = self.service.resolved_model() else {
                continue;
            };
            if model.id != job.model_id {
                // The model changed under the job: start over for the new one.
                log::info!(
                    "embedding.reindex_model_changed job={} from={} to={}",
                    job.id,
                    job.model_id,
                    model.id
                );
                if let Err(err) = self.store.purge_other_models(&model.id).await {
                    log::error!("embedding.reindex_purge_failed error={err}");
                }
                let coverage = match self.store.coverage(&model.id, model.dimensions).await {
                    Ok(c) => c,
                    Err(err) => {
                        self.fail(&mut job, cursor, &err).await;
                        return;
                    }
                };
                job.model_id = model.id.clone();
                job.total = if job.force {
                    coverage.eligible
                } else {
                    coverage.stale
                };
                job.done = 0;
                job.failed = 0;
                cursor = 0;
            }
            if job.status != ReindexJobStatus::Running {
                job.status = ReindexJobStatus::Running;
                job.pause_reason = None;
                self.save(&mut job, cursor).await;
            }
            let pending = self
                .store
                .pending(
                    &model.id,
                    model.dimensions,
                    cursor,
                    self.config.batch_size,
                    job.force,
                )
                .await;
            let (work, _next) = match pending {
                Ok(p) => p,
                Err(err) => {
                    self.fail(&mut job, cursor, &err).await;
                    return;
                }
            };
            let Some(last) = work.last().map(|w| w.memory_id) else {
                let now = Timestamp::now();
                // Every batch skipped as failed: nothing was indexed, so the job failed.
                job.status = if job.failed > 0 && job.done == 0 {
                    ReindexJobStatus::Failed
                } else {
                    ReindexJobStatus::Completed
                };
                job.pause_reason = None;
                job.finished_at = Some(now);
                self.save(&mut job, cursor).await;
                log::info!(
                    "embedding.reindex_completed job={} done={} failed={}",
                    job.id,
                    job.done,
                    job.failed
                );
                return;
            };
            let texts: Vec<String> = work.iter().map(|w| w.content.clone()).collect();
            let embedded = tokio::select! {
                result = self.service.embed(texts) => Some(result),
                _ = wake.notified() => None,
            };
            let Some(result) = embedded else {
                continue; // cancelled (or woken) mid-batch: the batch is redone or the job ends
            };
            match result {
                Ok(vectors) => {
                    failed_batches = 0;
                    for (item, vector) in work.iter().zip(vectors) {
                        let stored = self
                            .store
                            .put_vector(
                                item.memory_id,
                                &model.id,
                                model.dimensions,
                                pack_normalized(&vector),
                                &content_sha256(&item.content),
                            )
                            .await;
                        match stored {
                            Ok(_) => job.done += 1,
                            Err(err) => {
                                log::error!(
                                    "embedding.reindex_put_failed id={} error={err}",
                                    item.memory_id
                                );
                                job.failed += 1;
                            }
                        }
                    }
                    cursor = last;
                    self.save(&mut job, cursor).await;
                }
                Err(err)
                    if matches!(
                        err.code,
                        ErrorCode::MemoryCapExceeded | ErrorCode::ResourceExhausted
                    ) =>
                {
                    // The chat model holds the budget (or evicted the worker mid-batch): wait.
                    job.status = ReindexJobStatus::Paused;
                    job.pause_reason = Some("the chat model needs the memory".into());
                    self.save(&mut job, cursor).await;
                    self.sleep_or_wake(&wake).await;
                }
                Err(err) => {
                    failed_batches += 1;
                    log::error!(
                        "embedding.reindex_batch_failed job={} attempt={failed_batches} error={err}",
                        job.id
                    );
                    if failed_batches >= self.config.max_failed_batches {
                        // Skip this batch: count it, move on; give up after too many in a row.
                        job.failed += work.len() as i64;
                        cursor = last;
                        job.error = Some(err.message.clone());
                        self.save(&mut job, cursor).await;
                        if failed_batches >= self.config.max_failed_batches * 2 {
                            self.fail(&mut job, cursor, &err).await;
                            return;
                        }
                    } else {
                        self.sleep_or_wake(&wake).await;
                    }
                }
            }
        }
    }

    async fn fail(&self, job: &mut EmbeddingReindexJob, cursor: i64, err: &LaiError) {
        let now = Timestamp::now();
        job.status = ReindexJobStatus::Failed;
        job.pause_reason = None;
        job.error = Some(err.message.clone());
        job.finished_at = Some(now);
        self.save(job, cursor).await;
        log::error!("embedding.reindex_failed job={} error={err}", job.id);
    }

    /// The id of the running job.
    pub fn running_job_id(&self) -> Option<Uuid> {
        self.run_slot().as_ref().map(|r| r.job_id)
    }

    /// Everything `memory.embeddings_status` reports.
    pub async fn status(&self) -> LaiResult<EmbeddingsStatus> {
        let model = self.service.resolved_model();
        let coverage = match &model {
            Some(m) => self.store.coverage(&m.id, m.dimensions).await?,
            // No model: nothing can be indexed; every searchable memory is waiting.
            None => self.store.coverage("", 0).await?,
        };
        Ok(EmbeddingsStatus {
            enabled: self.service.enabled(),
            model_id: self.service.model_id_setting(),
            model,
            available_models: self.service.available_models(),
            worker: self.service.status(),
            eligible: coverage.eligible,
            indexed: coverage.indexed,
            stale: coverage.stale,
            job: self.current().await?,
        })
    }

    /// Resume an interrupted job, else start one when memories lack an up-to-date vector (at core
    /// start and after the embedding settings change). Returns the job that runs, if any.
    pub async fn catch_up(&self) -> LaiResult<Option<EmbeddingReindexJob>> {
        let _transition = self.transition.lock().await;
        if let Some(job) = self.running_job() {
            return Ok(Some(job));
        }
        if !self.service.enabled() {
            return Ok(None);
        }
        let Some(model) = self.service.resolved_model() else {
            return Ok(None);
        };
        if let Some(job) = self.resume_locked().await? {
            return Ok(Some(job));
        }
        let coverage = self.store.coverage(&model.id, model.dimensions).await?;
        if coverage.stale == 0 {
            return Ok(None);
        }
        self.start_locked(false).await.map(Some)
    }
}
