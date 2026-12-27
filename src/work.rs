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
}

tokio::task_local! {
    static LEASE: Lease;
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

pub(crate) async fn admit_cpu() -> std::io::Result<CpuPermit> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    checkpoint()?;
    let slot = SLOTS.acquire().await.map_err(std::io::Error::other)?;
    checkpoint()?;
    Ok(CpuPermit(slot))
}

impl CpuPermit {
    pub(crate) async fn run<T: Send + 'static>(
        self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<T> {
        spawn_blocking(move || {
            let _slot = self.0;
            checkpoint()?;
            Ok(job())
        })
        .await
        .map_err(std::io::Error::other)?
    }
}
