//! Admission, deadlines, and cancellation for CPU-bound routing work.
//!
//! [`WorkerPool::run`] is the only place that moves work onto the blocking pool. It covers
//! queueing *and* execution with one deadline, so a request never outlives the timeout the
//! operator configured (or the platform's own request timeout sitting above it).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use brouter_core::LegHelper;
use brouter_mapaccess::io_context::{BlockingWaitYielder, enter_request_io_context};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Time budget for one job.
#[derive(Debug, Clone, Copy)]
pub struct JobLimits {
    /// Total budget covering queue admission and execution.
    pub timeout: Duration,
    /// How long the job may wait for a free worker (capped by `timeout`).
    pub max_queue_wait: Duration,
}

impl JobLimits {
    /// Allows the job to spend its whole budget waiting for a worker.
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            max_queue_wait: timeout,
        }
    }

    #[must_use]
    pub fn with_max_queue_wait(mut self, max_queue_wait: Duration) -> Self {
        self.max_queue_wait = max_queue_wait;
        self
    }
}

/// Reasons a job produced no result of its own.
#[derive(Debug, Error)]
pub enum JobError {
    #[error("server shutting down")]
    ShuttingDown,
    #[error("operation cancelled")]
    Cancelled,
    #[error("no worker became available within {0:?}")]
    QueueTimeout(Duration),
    #[error("operation timed out after {0:?}")]
    DeadlineExceeded(Duration),
    #[error("internal worker failure: {0}")]
    WorkerFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitPhase {
    Pending,
    Committing,
    Cancelled,
}

/// Serializes cancellation with a job's side effects.
///
/// A job calls [`CommitGate::begin_commit`] right before mutating disk. From then on the
/// caller waits for the outcome, so it never reports a cancellation for work that was saved.
#[derive(Debug)]
pub struct CommitGate {
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    phase: Mutex<CommitPhase>,
}

impl CommitGate {
    pub fn new(cancel: Arc<AtomicBool>, deadline: Instant) -> Self {
        Self {
            cancel,
            deadline,
            phase: Mutex::new(CommitPhase::Pending),
        }
    }

    /// Enters the commit phase, or returns `false` if the job was cancelled or is out of time.
    #[must_use]
    pub fn begin_commit(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if *phase == CommitPhase::Cancelled
            || self.cancel.load(Ordering::Relaxed)
            || Instant::now() >= self.deadline
        {
            return false;
        }
        *phase = CommitPhase::Committing;
        true
    }

    /// Requests cancellation. Returns `false` when a commit is already under way.
    fn try_abort(&self) -> bool {
        self.cancel.store(true, Ordering::Relaxed);
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if *phase == CommitPhase::Committing {
            return false;
        }
        *phase = CommitPhase::Cancelled;
        true
    }
}

/// Sets the cancellation flag when the caller goes away (e.g. an HTTP client disconnects).
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Handed to a running job so it can observe cancellation, its deadline, and commit safely.
#[derive(Debug)]
pub struct JobContext {
    cancel: Arc<AtomicBool>,
    gate: Arc<CommitGate>,
    deadline: Instant,
    queue_time: Duration,
}

impl JobContext {
    pub fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancel
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn gate(&self) -> &CommitGate {
        &self.gate
    }

    /// Budget left before the deadline.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// How long the job waited for a worker.
    pub fn queue_time(&self) -> Duration {
        self.queue_time
    }
}

/// Which admission lane a job may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobClass {
    /// Long or unknown work: competes for the normal worker permits only.
    Normal,
    /// Short, request-classified work: may also use a spare express permit when no normal
    /// permit is free.
    Express,
    /// Profile writes with blocking filesystem/network I/O: uses its own serialized permit so
    /// it never occupies a routing or express permit.
    Upload,
}

/// Bounded pool of blocking workers. Clones share the same permits.
#[derive(Debug, Clone)]
pub struct WorkerPool {
    semaphore: Arc<Semaphore>,
    express_semaphore: Arc<Semaphore>,
    upload_semaphore: Arc<Semaphore>,
}

impl WorkerPool {
    pub fn new(workers: usize) -> Self {
        Self::with_express_permits(workers, 1)
    }

    /// Creates a pool with `workers` normal permits plus `express_permits` extra permits that
    /// only [`JobClass::Express`] jobs may use.
    pub fn with_express_permits(workers: usize, express_permits: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(workers.max(1))),
            express_semaphore: Arc::new(Semaphore::new(express_permits)),
            upload_semaphore: Arc::new(Semaphore::new(1)),
        }
    }

    pub fn from_semaphore(semaphore: Arc<Semaphore>) -> Self {
        // A zero-capacity semaphore (used by tests to model a shut-down server) gets no express
        // lane either; otherwise default to one spare express permit.
        let express = if semaphore.available_permits() > 0 { 1 } else { 0 };
        Self::from_semaphore_with_express(semaphore, express)
    }

    /// Creates a pool around an existing normal semaphore plus `express_permits` extra permits
    /// that only [`JobClass::Express`] jobs may use.
    pub fn from_semaphore_with_express(semaphore: Arc<Semaphore>, express_permits: usize) -> Self {
        let uploads = if semaphore.available_permits() > 0 { 1 } else { 0 };
        Self {
            semaphore,
            express_semaphore: Arc::new(Semaphore::new(express_permits)),
            upload_semaphore: Arc::new(Semaphore::new(uploads)),
        }
    }

    /// Lets a running route use a second worker for one leg at a time, while no other request
    /// needs it. Must be called from inside [`Self::run`].
    pub(crate) fn leg_helper(&self) -> Option<LegHelper> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let semaphore = Arc::clone(&self.semaphore);
        Some(Arc::new(move || {
            let permit = Arc::clone(&semaphore).try_acquire_owned().ok()?;
            Some(Box::new(SemaphorePermitYielder::new(
                Arc::clone(&semaphore),
                permit,
                runtime.clone(),
            )))
        }))
    }

    fn try_acquire_lane(&self, class: JobClass) -> Option<(Arc<Semaphore>, OwnedSemaphorePermit)> {
        if class == JobClass::Upload {
            return Arc::clone(&self.upload_semaphore)
                .try_acquire_owned()
                .ok()
                .map(|permit| (Arc::clone(&self.upload_semaphore), permit));
        }
        if let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_owned() {
            return Some((Arc::clone(&self.semaphore), permit));
        }
        if class == JobClass::Express
            && let Ok(permit) = Arc::clone(&self.express_semaphore).try_acquire_owned()
        {
            return Some((Arc::clone(&self.express_semaphore), permit));
        }
        None
    }

    async fn acquire_lane(
        &self,
        class: JobClass,
    ) -> Result<(Arc<Semaphore>, OwnedSemaphorePermit), JobError> {
        match class {
            JobClass::Normal => {
                let permit = Arc::clone(&self.semaphore)
                    .acquire_owned()
                    .await
                    .map_err(|_| JobError::ShuttingDown)?;
                Ok((Arc::clone(&self.semaphore), permit))
            }
            JobClass::Express => {
                let normal = Arc::clone(&self.semaphore).acquire_owned();
                let express = Arc::clone(&self.express_semaphore).acquire_owned();
                tokio::pin!(normal);
                tokio::pin!(express);
                tokio::select! {
                    res = &mut normal => Ok((
                        Arc::clone(&self.semaphore),
                        res.map_err(|_| JobError::ShuttingDown)?,
                    )),
                    res = &mut express => Ok((
                        Arc::clone(&self.express_semaphore),
                        res.map_err(|_| JobError::ShuttingDown)?,
                    )),
                }
            }
            JobClass::Upload => {
                let permit = Arc::clone(&self.upload_semaphore)
                    .acquire_owned()
                    .await
                    .map_err(|_| JobError::ShuttingDown)?;
                Ok((Arc::clone(&self.upload_semaphore), permit))
            }
        }
    }

    /// Runs `work` on a blocking worker under `limits`.
    ///
    /// `client_cancelled` resolves when the caller withdraws the request; pass
    /// [`std::future::pending`] if dropping the returned future is the only signal. The permit
    /// stays with the worker until it exits, even if the caller stops waiting.
    pub async fn run<T, F>(
        &self,
        class: JobClass,
        limits: JobLimits,
        client_cancelled: impl Future<Output = ()>,
        work: F,
    ) -> Result<T, JobError>
    where
        T: Send + 'static,
        F: FnOnce(&JobContext) -> T + Send + 'static,
    {
        let started = Instant::now();
        let deadline = started + limits.timeout;
        let queue_wait = limits.max_queue_wait.min(limits.timeout);
        let mut client_cancelled = std::pin::pin!(client_cancelled);

        let admission = async {
            // Closing the normal lane shuts down the whole pool, spare permits included.
            if self.semaphore.is_closed() {
                return Err(JobError::ShuttingDown);
            }
            if let Some(lane) = self.try_acquire_lane(class) {
                return Ok(lane);
            }
            if queue_wait.is_zero() {
                return Err(JobError::QueueTimeout(queue_wait));
            }
            let lane = self.acquire_lane(class).await?;
            if self.semaphore.is_closed() {
                return Err(JobError::ShuttingDown);
            }
            // A busy runtime may deliver the permit after the limit but before the timer.
            if started.elapsed() >= queue_wait {
                return Err(JobError::QueueTimeout(queue_wait));
            }
            Ok(lane)
        };
        let (permit_semaphore, permit) = tokio::select! {
            biased;
            () = &mut client_cancelled => return Err(JobError::Cancelled),
            admitted = admission => admitted?,
            () = tokio::time::sleep(queue_wait) => return Err(JobError::QueueTimeout(queue_wait)),
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancel));
        let gate = Arc::new(CommitGate::new(Arc::clone(&cancel), deadline));
        let job = JobContext {
            cancel: Arc::clone(&cancel),
            gate: Arc::clone(&gate),
            deadline,
            queue_time: started.elapsed(),
        };
        let yielder = SemaphorePermitYielder::new(
            permit_semaphore,
            permit,
            tokio::runtime::Handle::current(),
        );

        // `None` means the job was cancelled or ran out of time before a thread picked it up.
        let mut handle = tokio::task::spawn_blocking(move || {
            if job.is_cancelled() || job.remaining().is_zero() {
                return None;
            }
            // Owns the permit until the work completes, yielding it only while parked on an
            // on-demand `.rd5` download.
            let _io_guard =
                enter_request_io_context(cancel, Some(deadline), Some(Box::new(yielder)));
            Some(work(&job))
        });

        // Cancellation and the deadline win over a result that arrives too late, unless the job
        // already started committing.
        let aborted = tokio::select! {
            biased;
            () = &mut client_cancelled => JobError::Cancelled,
            () = tokio::time::sleep_until(deadline.into()) => {
                JobError::DeadlineExceeded(limits.timeout)
            }
            finished = &mut handle => {
                let result = finished.map_err(worker_failed)?;
                // The timer has millisecond resolution, so check the clock as well.
                let late = Instant::now() >= deadline && gate.try_abort();
                return match result {
                    Some(value) if !late => Ok(value),
                    None if !late => Err(JobError::Cancelled),
                    _ => Err(JobError::DeadlineExceeded(limits.timeout)),
                };
            }
        };
        if gate.try_abort() {
            return Err(aborted);
        }
        handle.await.map_err(worker_failed)?.ok_or(aborted)
    }
}

fn worker_failed(err: tokio::task::JoinError) -> JobError {
    JobError::WorkerFailed(err.to_string())
}

/// [`BlockingWaitYielder`] backed by a Tokio [`Semaphore`] so blocking workers release
/// their concurrency permit during idle on-demand `.rd5` downloads and re-acquire it
/// before resuming CPU-bound routing.
///
/// Must only be used from `spawn_blocking` / dedicated blocking threads, never from a
/// Tokio async worker thread (re-acquisition uses `Handle::block_on`).
#[derive(Debug)]
pub struct SemaphorePermitYielder {
    semaphore: Arc<Semaphore>,
    permit: Option<OwnedSemaphorePermit>,
    runtime: tokio::runtime::Handle,
}

impl SemaphorePermitYielder {
    pub fn new(
        semaphore: Arc<Semaphore>,
        permit: OwnedSemaphorePermit,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            semaphore,
            permit: Some(permit),
            runtime,
        }
    }
}

impl BlockingWaitYielder for SemaphorePermitYielder {
    fn release(&mut self) {
        self.permit = None;
    }

    fn reacquire(&mut self, cancel: &AtomicBool, deadline: Option<Instant>) -> bool {
        if self.permit.is_some() {
            return true;
        }
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        // Pool is draining: let already-admitted jobs finish while new work is rejected.
        if self.semaphore.is_closed() {
            return true;
        }
        if let Ok(permit) = self.semaphore.clone().try_acquire_owned() {
            self.permit = Some(permit);
            return true;
        }
        let sem = Arc::clone(&self.semaphore);
        let acquired = self.runtime.block_on(async move {
            let mut acq = std::pin::pin!(sem.acquire_owned());
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let slice = match deadline {
                    Some(d) => {
                        let rem = d.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return None;
                        }
                        rem.min(Duration::from_millis(25))
                    }
                    None => Duration::from_millis(25),
                };
                tokio::select! {
                    biased;
                    res = &mut acq => return res.ok(),
                    () = tokio::time::sleep(slice) => {}
                }
            }
        });
        match acquired {
            Some(permit) => {
                self.permit = Some(permit);
                true
            }
            None if self.semaphore.is_closed()
                && !cancel.load(Ordering::Relaxed)
                && deadline.is_none_or(|d| Instant::now() < d) =>
            {
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(timeout_ms: u64) -> JobLimits {
        JobLimits::new(Duration::from_millis(timeout_ms))
    }

    /// Occupies the pool's only worker until the returned sender is dropped.
    async fn saturate(pool: &WorkerPool) -> std::sync::mpsc::Sender<()> {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        let pool = pool.clone();
        tokio::spawn(async move {
            pool.run(
                JobClass::Normal,
                limits(10_000),
                std::future::pending(),
                move |_| {
                    let _ = started.send(());
                    let _ = wait.recv();
                },
            )
            .await
        });
        running.await.unwrap();
        release
    }

    #[tokio::test]
    async fn a_leg_helper_uses_a_free_worker_and_gives_it_back() {
        let pool = WorkerPool::with_express_permits(2, 0);
        let helper = pool.leg_helper().unwrap();
        let _route = pool.try_acquire_lane(JobClass::Normal).unwrap();
        let permit = helper().expect("one worker is free");
        assert!(pool.try_acquire_lane(JobClass::Normal).is_none());
        assert!(helper().is_none(), "never more searches than workers");

        // A request that waits gets the worker as soon as the current leg is done.
        let waiting = tokio::spawn({
            let pool = pool.clone();
            async move { pool.acquire_lane(JobClass::Normal).await.unwrap() }
        });
        tokio::task::yield_now().await;
        drop(permit);
        assert!(helper().is_none(), "the waiting request goes first");
        drop(waiting.await.unwrap());
        assert!(helper().is_some());
    }

    #[tokio::test]
    async fn queueing_spends_the_same_budget_as_execution() {
        let pool = WorkerPool::new(1);
        let release = saturate(&pool).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(release);
        });

        let (queued, remaining) = pool
            .run(
                JobClass::Normal,
                limits(5_000),
                std::future::pending(),
                |job| (job.queue_time(), job.remaining()),
            )
            .await
            .unwrap();
        assert!(queued >= Duration::from_millis(100), "queued {queued:?}");
        assert!(
            queued + remaining <= Duration::from_millis(5_000),
            "queue {queued:?} + remaining {remaining:?} must fit the total budget"
        );
    }

    #[tokio::test]
    async fn zero_queue_wait_fast_fails_without_waiting() {
        let pool = WorkerPool::new(1);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let started = Instant::now();
        let res = pool
            .run(
                JobClass::Normal,
                limits(10_000).with_max_queue_wait(Duration::ZERO),
                std::future::pending(),
                |_| "never",
            )
            .await;
        assert!(
            matches!(res, Err(JobError::QueueTimeout(d)) if d.is_zero()),
            "got {res:?}"
        );
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn saturated_pool_rejects_after_max_queue_wait() {
        let pool = WorkerPool::new(1);
        let _release = saturate(&pool).await;
        let started = Instant::now();
        let res = pool
            .run(
                JobClass::Normal,
                limits(10_000).with_max_queue_wait(Duration::from_millis(50)),
                std::future::pending(),
                |_| (),
            )
            .await;
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn deadline_cancels_the_worker_and_frees_its_permit() {
        let pool = WorkerPool::new(1);
        let res = pool
            .run(
                JobClass::Normal,
                limits(50),
                std::future::pending(),
                |job| {
                    while !job.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                },
            )
            .await;
        assert!(
            matches!(res, Err(JobError::DeadlineExceeded(_))),
            "got {res:?}"
        );
        pool.run(
            JobClass::Normal,
            limits(5_000),
            std::future::pending(),
            |_| (),
        )
        .await
        .expect("permit released once the cancelled worker exits");
    }

    #[tokio::test]
    async fn dropping_the_caller_cancels_the_worker() {
        let pool = WorkerPool::new(1);
        let (started, running) = tokio::sync::oneshot::channel();
        let (seen, observed) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(async move {
            pool.run(
                JobClass::Normal,
                limits(10_000),
                std::future::pending(),
                move |job| {
                    let _ = started.send(());
                    while !job.is_cancelled() && !job.remaining().is_zero() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let _ = seen.send(job.is_cancelled());
                },
            )
            .await
        });
        running.await.unwrap();
        caller.abort();
        assert!(observed.await.unwrap(), "worker must see the cancellation");
    }

    #[tokio::test]
    async fn started_commit_reports_its_outcome_instead_of_a_timeout() {
        let pool = WorkerPool::new(1);
        let saved = pool
            .run(
                JobClass::Normal,
                limits(50),
                std::future::pending(),
                |job| {
                    assert!(job.gate().begin_commit());
                    std::thread::sleep(Duration::from_millis(200));
                    "saved"
                },
            )
            .await
            .unwrap();
        assert_eq!(saved, "saved");
    }

    #[test]
    fn cancelled_gate_refuses_to_commit() {
        let gate = CommitGate::new(Arc::default(), Instant::now() + Duration::from_secs(60));
        assert!(gate.try_abort());
        assert!(!gate.begin_commit());
    }

    #[test]
    fn expired_gate_refuses_to_commit() {
        let gate = CommitGate::new(Arc::default(), Instant::now());
        assert!(!gate.begin_commit());
        assert!(gate.try_abort());
    }

    // The next three tests block the runtime's only thread, so several events are already due
    // when `run` is polled again.

    #[tokio::test]
    async fn result_after_the_deadline_is_a_timeout() {
        let pool = WorkerPool::new(1);
        let (res, ()) = tokio::join!(
            pool.run(JobClass::Normal, limits(20), std::future::pending(), |_| {
                std::thread::sleep(Duration::from_millis(40));
            }),
            async { std::thread::sleep(Duration::from_millis(120)) }
        );
        assert!(
            matches!(res, Err(JobError::DeadlineExceeded(_))),
            "got {res:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_wins_over_a_finished_result() {
        let pool = WorkerPool::new(1);
        let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
        let (res, ()) = tokio::join!(
            pool.run(
                JobClass::Normal,
                limits(10_000),
                async {
                    let _ = cancelled.await;
                },
                // Still running when `run` is polled first, finished when it is polled again.
                |_| std::thread::sleep(Duration::from_millis(100))
            ),
            async {
                std::thread::sleep(Duration::from_millis(300));
                let _ = cancel.send(());
            }
        );
        assert!(matches!(res, Err(JobError::Cancelled)), "got {res:?}");
    }

    #[tokio::test]
    async fn worker_freed_after_the_queue_limit_is_not_used() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        let pool = WorkerPool::from_semaphore(semaphore);
        let ran = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&ran);
        let (res, ()) = tokio::join!(
            pool.run(
                JobClass::Normal,
                limits(10_000).with_max_queue_wait(Duration::from_millis(20)),
                std::future::pending(),
                move |_| seen.store(true, Ordering::Relaxed),
            ),
            async move {
                std::thread::sleep(Duration::from_millis(60));
                drop(permit);
            }
        );
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        assert!(!ran.load(Ordering::Relaxed));
    }

    #[test]
    fn job_that_expires_before_a_thread_is_free_never_runs() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = wait.recv();
            });
            let pool = WorkerPool::new(1);
            let ran = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&ran);
            let res = pool
                .run(
                    JobClass::Normal,
                    limits(30),
                    std::future::pending(),
                    move |_| {
                        seen.store(true, Ordering::Relaxed);
                    },
                )
                .await;
            assert!(
                matches!(res, Err(JobError::DeadlineExceeded(_))),
                "got {res:?}"
            );
            drop(release);
            blocker.await.unwrap();
            pool.run(
                JobClass::Normal,
                limits(5_000),
                std::future::pending(),
                |_| (),
            )
            .await
            .expect("permit released without running the expired job");
            assert!(!ran.load(Ordering::Relaxed));
        });
    }

    async fn exercise_yielder_reacquire_after_contention() {
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.clone().acquire_owned().await.unwrap();
        let runtime = tokio::runtime::Handle::current();
        let join = tokio::task::spawn_blocking(move || {
            let mut yielder = SemaphorePermitYielder::new(sem, permit, runtime);
            yielder.release();
            let holder_sem = yielder.semaphore.clone();
            let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
            yielder.runtime.spawn(async move {
                let _permit = holder_sem.acquire_owned().await.unwrap();
                let _ = acquired_tx.send(());
                tokio::time::sleep(Duration::from_millis(60)).await;
            });
            // Ensure the spawned holder grabbed the released permit before re-acquiring,
            // forcing the contended Handle::block_on path rather than try_acquire.
            acquired_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("holder task must acquire released permit");
            let cancel = AtomicBool::new(false);
            let started = Instant::now();
            let ok = yielder.reacquire(&cancel, None);
            assert!(ok, "permit re-acquire must succeed after contention clears");
            assert!(
                started.elapsed() >= Duration::from_millis(20),
                "expected re-acquire to wait for contended holder"
            );
        });
        join.await.expect("blocking yielder task must not panic");
    }

    #[tokio::test]
    async fn semaphore_permit_yielder_reacquires_on_current_thread_runtime() {
        exercise_yielder_reacquire_after_contention().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn semaphore_permit_yielder_reacquires_on_multi_thread_runtime() {
        exercise_yielder_reacquire_after_contention().await;
    }

    #[tokio::test]
    async fn closed_pool_refuses_every_lane() {
        let semaphore = Arc::new(Semaphore::new(1));
        let pool = WorkerPool::from_semaphore(Arc::clone(&semaphore));
        semaphore.close();
        for class in [JobClass::Normal, JobClass::Express, JobClass::Upload] {
            let res = pool
                .run(class, limits(5_000), std::future::pending(), |_| ())
                .await;
            assert!(
                matches!(res, Err(JobError::ShuttingDown)),
                "{class:?}: {res:?}"
            );
        }
    }

    #[tokio::test]
    async fn express_job_uses_normal_permit_first_when_free() {
        let pool = WorkerPool::new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let pool_task = pool.clone();
        let task = tokio::spawn(async move {
            pool_task
                .run(
                    JobClass::Express,
                    limits(5_000),
                    std::future::pending(),
                    move |_| {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                    },
                )
                .await
        });
        started_rx.await.unwrap();
        assert_eq!(pool.semaphore.available_permits(), 0);
        assert_eq!(
            pool.express_semaphore.available_permits(),
            1,
            "spare express permit must stay free while a normal permit is available"
        );
        drop(release_tx);
        task.await.unwrap().unwrap();
        assert_eq!(pool.semaphore.available_permits(), 1);
        assert_eq!(pool.express_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn express_job_uses_spare_permit_while_normal_workers_are_busy() {
        let pool = WorkerPool::new(1);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let res = pool
            .run(
                JobClass::Express,
                limits(1_000),
                std::future::pending(),
                |_| "short",
            )
            .await;
        assert_eq!(res.unwrap(), "short");
        assert_eq!(pool.semaphore.available_permits(), 0);
        assert_eq!(pool.express_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn normal_job_never_uses_express_permit() {
        let pool = WorkerPool::new(1);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let res = pool
            .run(
                JobClass::Normal,
                limits(1_000).with_max_queue_wait(Duration::from_millis(30)),
                std::future::pending(),
                |_| "never",
            )
            .await;
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        assert_eq!(
            pool.express_semaphore.available_permits(),
            1,
            "normal jobs must leave the express lane alone"
        );
    }

    #[tokio::test]
    async fn express_job_runs_while_both_normal_and_express_have_other_work() {
        let pool = WorkerPool::new(1);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let _express = Arc::clone(&pool.express_semaphore)
            .try_acquire_owned()
            .unwrap();
        let res = pool
            .run(
                JobClass::Express,
                limits(1_000).with_max_queue_wait(Duration::from_millis(30)),
                std::future::pending(),
                |_| "never",
            )
            .await;
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        assert_eq!(pool.semaphore.available_permits(), 0);
        assert_eq!(pool.express_semaphore.available_permits(), 0);
    }

    #[tokio::test]
    async fn occupied_express_lane_does_not_block_normal_job() {
        let pool = WorkerPool::new(1);
        let _express = Arc::clone(&pool.express_semaphore)
            .try_acquire_owned()
            .unwrap();
        let res = pool
            .run(
                JobClass::Normal,
                limits(1_000),
                std::future::pending(),
                |_| "normal",
            )
            .await;
        assert_eq!(res.unwrap(), "normal");
    }

    #[tokio::test]
    async fn express_job_takes_whichever_lane_frees_first() {
        for free_normal in [true, false] {
            let pool = WorkerPool::new(1);
            let normal_hold = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
            let express_hold = Arc::clone(&pool.express_semaphore)
                .try_acquire_owned()
                .unwrap();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let pool_task = pool.clone();
            let task = tokio::spawn(async move {
                pool_task
                    .run(
                        JobClass::Express,
                        limits(5_000),
                        std::future::pending(),
                        move |_| {
                            let _ = started_tx.send(());
                        },
                    )
                    .await
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            let other_hold = if free_normal {
                drop(normal_hold);
                express_hold
            } else {
                drop(express_hold);
                normal_hold
            };
            started_rx.await.unwrap();
            task.await.unwrap().unwrap();
            drop(other_hold);
            assert_eq!(pool.semaphore.available_permits(), 1);
            assert_eq!(pool.express_semaphore.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn cancelling_express_waiter_between_lanes_returns_permits() {
        let pool = WorkerPool::new(1);
        for _ in 0..200 {
            let normal_hold = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
            let express_hold = Arc::clone(&pool.express_semaphore)
                .try_acquire_owned()
                .unwrap();
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
            let pool_task = pool.clone();
            let task = tokio::spawn(async move {
                pool_task
                    .run(
                        JobClass::Express,
                        limits(5_000),
                        async move {
                            let _ = cancel_rx.await;
                        },
                        |_| (),
                    )
                    .await
            });
            // Let the job register as a waiter on both lanes.
            tokio::time::sleep(Duration::from_millis(1)).await;
            // Release both lanes and cancel in the same turn, racing the inner select.
            drop(normal_hold);
            drop(express_hold);
            let _ = cancel_tx.send(());
            let res = task.await.unwrap();
            assert!(
                matches!(res, Err(JobError::Cancelled) | Ok(())),
                "unexpected result {res:?}"
            );
            assert_eq!(pool.semaphore.available_permits(), 1);
            assert_eq!(pool.express_semaphore.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn queued_express_timeout_returns_permit() {
        let pool = WorkerPool::new(1);
        let normal_hold = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let express_hold = Arc::clone(&pool.express_semaphore)
            .try_acquire_owned()
            .unwrap();
        let res = pool
            .run(
                JobClass::Express,
                limits(1_000).with_max_queue_wait(Duration::from_millis(20)),
                std::future::pending(),
                |_| (),
            )
            .await;
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        drop(normal_hold);
        drop(express_hold);
        assert_eq!(pool.semaphore.available_permits(), 1);
        assert_eq!(pool.express_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn express_permit_yielder_reacquires_the_express_lane() {
        let pool = WorkerPool::with_express_permits(1, 1);
        let normal_hold = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let (lane_sem, permit) = pool.acquire_lane(JobClass::Express).await.unwrap();
        assert!(Arc::ptr_eq(&lane_sem, &pool.express_semaphore));
        let runtime = tokio::runtime::Handle::current();
        let join = tokio::task::spawn_blocking(move || {
            let mut yielder = SemaphorePermitYielder::new(lane_sem, permit, runtime);
            yielder.release();
            let cancel = AtomicBool::new(false);
            assert!(yielder.reacquire(&cancel, None));
            // The normal lane must still be held by the other job.
            assert_eq!(yielder.semaphore.available_permits(), 0);
        });
        join.await.unwrap();
        assert_eq!(pool.semaphore.available_permits(), 0);
        assert_eq!(pool.express_semaphore.available_permits(), 1);
        drop(normal_hold);
    }

    #[tokio::test]
    async fn upload_job_uses_its_own_permit_and_never_the_routing_lanes() {
        let pool = WorkerPool::new(1);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let _express = Arc::clone(&pool.express_semaphore)
            .try_acquire_owned()
            .unwrap();
        let res = pool
            .run(
                JobClass::Upload,
                limits(1_000),
                std::future::pending(),
                |_| "uploaded",
            )
            .await;
        assert_eq!(res.unwrap(), "uploaded");
        assert_eq!(pool.upload_semaphore.available_permits(), 1);
        assert_eq!(pool.semaphore.available_permits(), 0);
        assert_eq!(pool.express_semaphore.available_permits(), 0);
    }

    #[tokio::test]
    async fn upload_jobs_serialize_on_their_single_permit() {
        let pool = WorkerPool::new(2);
        let _normal = Arc::clone(&pool.semaphore).try_acquire_owned().unwrap();
        let _express = Arc::clone(&pool.express_semaphore)
            .try_acquire_owned()
            .unwrap();
        let _upload = Arc::clone(&pool.upload_semaphore)
            .try_acquire_owned()
            .unwrap();
        let res = pool
            .run(
                JobClass::Upload,
                limits(1_000).with_max_queue_wait(Duration::from_millis(20)),
                std::future::pending(),
                |_| (),
            )
            .await;
        assert!(matches!(res, Err(JobError::QueueTimeout(_))), "got {res:?}");
        // A cheap route still runs on the express lane while an upload is parked.
        let route = pool
            .run(
                JobClass::Express,
                limits(1_000),
                std::future::pending(),
                |_| "route",
            )
            .await;
        assert_eq!(route.unwrap(), "route");
    }

    #[tokio::test]
    async fn closing_pool_during_yielded_permit_lets_admitted_job_finish() {
        use brouter_mapaccess::io_context::with_yielded_permit;

        // 1. Fast path: pool closes before reacquire() is called.
        let pool = WorkerPool::new(1);
        let sem = Arc::clone(&pool.semaphore);
        let (yielded_tx, yielded_rx) = tokio::sync::oneshot::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::spawn(async move {
            pool.run(
                JobClass::Normal,
                limits(2_000),
                std::future::pending(),
                move |_job| {
                    with_yielded_permit(|| {
                        let _ = yielded_tx.send(());
                        let _ = resume_rx.recv();
                    })
                },
            )
            .await
        });
        yielded_rx.await.unwrap();
        sem.close();
        resume_tx.send(()).unwrap();
        assert!(handle.await.unwrap().unwrap().1);

        // 2. Waiting path: acquire_owned() is already parked when pool closes.
        let pool2 = WorkerPool::new(1);
        let sem2 = Arc::clone(&pool2.semaphore);
        let blocker = Arc::clone(&sem2).try_acquire_owned().unwrap();
        let handle_rt = tokio::runtime::Handle::current();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut yielder = SemaphorePermitYielder::new(Arc::clone(&sem2), blocker, handle_rt.clone());
        yielder.release();
        let blocker2 = Arc::clone(&sem2).try_acquire_owned().unwrap();
        let cancel_bg = Arc::clone(&cancel);
        let waiter = tokio::task::spawn_blocking(move || {
            yielder.reacquire(&cancel_bg, Some(Instant::now() + Duration::from_secs(2)))
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        sem2.close();
        drop(blocker2);
        assert!(waiter.await.unwrap(), "closed pool during wait must let admitted job continue");

        // 3. Cancellation still wins over a closed pool.
        let sem3 = Arc::new(Semaphore::new(1));
        let p3 = Arc::clone(&sem3).try_acquire_owned().unwrap();
        let mut yielder3 = SemaphorePermitYielder::new(Arc::clone(&sem3), p3, handle_rt);
        yielder3.release();
        sem3.close();
        let cancelled = AtomicBool::new(true);
        assert!(!yielder3.reacquire(&cancelled, None));
        let expired = AtomicBool::new(false);
        assert!(!yielder3.reacquire(&expired, Some(Instant::now() - Duration::from_secs(1))));
    }
}
