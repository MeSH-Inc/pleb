//! Carry the lifetime of an admitted request into its blocking work. This is
//! resource and cancellation state only, with no storage or network authority.
//! A dropped JoinHandle cannot release the caller's slot while a job is live.
use std::future::Future;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone)]
struct Lease {
    cancelled: Arc<AtomicBool>,
    _owner: Arc<dyn Send + Sync>,
    #[cfg(test)]
    gate: Option<test_gate::Gate>,
}

tokio::task_local! {
    static LEASE: Lease;
    // Direct fetches can lose their waiter without having an MCP lease.
    static CPU_CANCELLED: Arc<AtomicBool>;
}

pub(crate) async fn scope<F: Future>(
    cancelled: Arc<AtomicBool>,
    owner: impl Send + Sync + 'static,
    future: F,
) -> F::Output {
    LEASE
        .scope(
            Lease {
                cancelled,
                _owner: Arc::new(owner),
                #[cfg(test)]
                gate: test_gate::CURRENT.try_with(Clone::clone).ok(),
            },
            future,
        )
        .await
}

/// Call at spawn, before execution can move to another task.
pub(crate) fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let lease = LEASE.try_with(Clone::clone).ok();
    async move {
        match lease {
            Some(lease) => LEASE.scope(lease, future).await,
            None => future.await,
        }
    }
}

pub(crate) fn spawn_blocking<F, T>(job: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let lease = LEASE.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || match lease {
        Some(lease) => LEASE.sync_scope(lease, job),
        None => job(),
    })
}

/// Check between independent read units. Once a mutation commits it must
/// complete, including cleanup, without observing cancellation.
pub(crate) fn checkpoint() -> std::io::Result<()> {
    if LEASE
        .try_with(|lease| lease.cancelled.load(Ordering::Acquire))
        .unwrap_or(false)
        || CPU_CANCELLED
            .try_with(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(false)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "request cancelled",
        ));
    }
    Ok(())
}

/// A CPU slot is held by the blocking operation, even if its awaiting task
/// goes away. Do not hold this permit across a network or subprocess wait.
pub(crate) struct CpuPermit(tokio::sync::SemaphorePermit<'static>);

const MAX_CPU_JOBS: usize = 4;

pub(crate) async fn admit_cpu() -> std::io::Result<CpuPermit> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CPU_JOBS);
    admit_from(&SLOTS).await
}

async fn admit_from(slots: &'static tokio::sync::Semaphore) -> std::io::Result<CpuPermit> {
    checkpoint()?;
    let slot = slots.acquire().await.map_err(std::io::Error::other)?;
    checkpoint()?;
    Ok(CpuPermit(slot))
}

struct CpuWaiter {
    cancelled: Arc<AtomicBool>,
    task: tokio::task::AbortHandle,
}

impl Drop for CpuWaiter {
    fn drop(&mut self) {
        // Abort prevents a queued blocking job from starting. An already
        // running job retains its admission and can stop at a checkpoint.
        self.cancelled.store(true, Ordering::Release);
        self.task.abort();
    }
}

impl CpuPermit {
    pub(crate) async fn run<T: Send + 'static>(
        self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<T> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&cancelled);
        let task = spawn_blocking(move || {
            let _slot = self.0;
            CPU_CANCELLED.sync_scope(worker_flag, || {
                checkpoint()?;
                #[cfg(test)]
                test_gate::pause(test_gate::Point::Cpu);
                let output = job();
                checkpoint()?;
                Ok(output)
            })
        });
        let _waiter = CpuWaiter {
            cancelled,
            task: task.abort_handle(),
        };
        task.await.map_err(std::io::Error::other)?
    }
}

/// Per-session rendezvous, isolated from concurrent tests and from
/// unrelated workers in the same process.
#[cfg(test)]
pub(crate) mod test_gate {
    use tokio::sync::mpsc;

    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Point {
        Cpu,
        BeforeRename,
    }

    pub(crate) type Stop = std::sync::mpsc::Sender<()>;
    #[derive(Clone)]
    pub(crate) struct Gate(Point, mpsc::UnboundedSender<Stop>);

    tokio::task_local! { pub(crate) static CURRENT: Gate; }

    pub(crate) fn new(point: Point) -> (Gate, mpsc::UnboundedReceiver<Stop>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Gate(point, tx), rx)
    }

    pub(crate) fn pause(point: Point) {
        let Ok(Some(Gate(target, tx))) = super::LEASE.try_with(|lease| lease.gate.clone()) else {
            return;
        };
        if target == point {
            let (stop, rx) = std::sync::mpsc::channel();
            tx.send(stop).unwrap();
            rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};
    use tokio::sync::{oneshot, Semaphore};
    use tokio::time::timeout;

    const WATCHDOG: Duration = Duration::from_secs(5);

    #[tokio::test(flavor = "current_thread")]
    async fn aborted_direct_and_leased_jobs_hold_all_four_slots_until_exit() {
        // Isolate the saturation test from unrelated requests in parallel tests.
        static SLOTS: Semaphore = Semaphore::const_new(MAX_CPU_JOBS);
        assert_eq!(MAX_CPU_JOBS, 4);
        let owners = Arc::new(Semaphore::new(2));
        let mut stops = Vec::new();
        let runtime_thread = std::thread::current().id();
        let (exit, mut exits) = tokio::sync::mpsc::unbounded_channel();
        for index in 0..MAX_CPU_JOBS {
            let permit = admit_from(&SLOTS).await.unwrap();
            let (start, started) = oneshot::channel();
            let (stop, release) = std::sync::mpsc::channel();
            let exit = exit.clone();
            let job = permit.run(move || {
                start.send(std::thread::current().id()).unwrap();
                release.recv_timeout(WATCHDOG).unwrap();
                exit.send(checkpoint().unwrap_err().kind()).unwrap();
            });
            let task = if index < 2 {
                let owner = owners.clone().acquire_owned().await.unwrap();
                tokio::spawn(scope(Arc::new(AtomicBool::new(false)), owner, job))
            } else {
                tokio::spawn(job)
            };
            assert_ne!(
                timeout(WATCHDOG, started).await.unwrap().unwrap(),
                runtime_thread
            );
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            stops.push(stop);
        }
        assert_eq!(owners.available_permits(), 0);
        let before = Instant::now();
        // A timer can run on the sole async worker. The fifth job cannot.
        assert!(timeout(Duration::from_millis(20), admit_from(&SLOTS))
            .await
            .is_err());
        assert_eq!(SLOTS.available_permits(), 0);
        let held = before.elapsed();
        let released = Instant::now();
        stops.pop().unwrap().send(()).unwrap();
        let next = timeout(WATCHDOG, admit_from(&SLOTS))
            .await
            .unwrap()
            .unwrap();
        eprintln!(
            "four aborted jobs held capacity for {held:?}, fifth admission after release {:?}",
            released.elapsed()
        );
        assert_eq!(next.run(|| 42).await.unwrap(), 42);
        for stop in stops {
            stop.send(()).unwrap();
        }
        for _ in 0..MAX_CPU_JOBS {
            assert_eq!(
                timeout(WATCHDOG, exits.recv()).await.unwrap(),
                Some(ErrorKind::Interrupted)
            );
        }
        let _returned = timeout(WATCHDOG, owners.acquire_many(2))
            .await
            .unwrap()
            .unwrap();
        let _all = timeout(WATCHDOG, SLOTS.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn cancellation_before_admission_or_dispatch_prevents_work() {
        static SLOTS: Semaphore = Semaphore::const_new(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let permit = admit_from(&SLOTS).await.unwrap();
        let pending = scope(cancelled.clone(), (), admit_from(&SLOTS));
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("occupied slot was admitted twice"),
            _ = tokio::task::yield_now() => {}
        }
        cancelled.store(true, Ordering::Release);
        let error = scope(
            cancelled.clone(),
            (),
            permit.run(|| panic!("cancelled job ran")),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
        assert!(pending
            .await
            .is_err_and(|e| e.kind() == ErrorKind::Interrupted));
        assert_eq!(SLOTS.available_permits(), 1);
        assert!(scope(cancelled, (), admit_from(&SLOTS)).await.is_err());
        assert_eq!(SLOTS.available_permits(), 1);
    }

    #[test]
    fn abandoned_job_queued_in_the_blocking_pool_never_runs() {
        static SLOTS: Semaphore = Semaphore::const_new(1);
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                // Hold the only thread so cancellation happens after dispatch
                // but before the worker has even entered its closure.
                let (start, started) = oneshot::channel();
                let (stop, release) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    start.send(()).unwrap();
                    release.recv_timeout(WATCHDOG).unwrap();
                });
                timeout(WATCHDOG, started).await.unwrap().unwrap();
                let ran = Arc::new(AtomicBool::new(false));
                let worker = Arc::clone(&ran);
                let permit = admit_from(&SLOTS).await.unwrap();
                tokio::select! {
                    biased;
                    _ = permit.run(move || worker.store(true, Ordering::Release)) => {
                        panic!("job ran on an occupied blocking pool")
                    }
                    _ = std::future::ready(()) => {}
                }
                stop.send(()).unwrap();
                blocker.await.unwrap();
                let next = timeout(WATCHDOG, admit_from(&SLOTS))
                    .await
                    .unwrap()
                    .unwrap();
                timeout(WATCHDOG, next.run(|| ())).await.unwrap().unwrap();
                assert!(!ran.load(Ordering::Acquire));
                assert_eq!(SLOTS.available_permits(), 1);
            });
    }
}
