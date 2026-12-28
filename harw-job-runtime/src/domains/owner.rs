use harw_job_core::NamespaceSegment;
use std::{
    fmt,
    future::Future,
    num::NonZeroU32,
    sync::{Arc, Mutex, mpsc},
    thread::{self, ThreadId},
};
use tokio::{
    runtime::{Builder, Handle},
    sync::{Semaphore, oneshot, watch},
    task::JoinHandle,
};

pub const MAX_IN_FLIGHT: u32 = 4096;
pub const MAX_BLOCKING_THREADS: u32 = 64;

#[derive(Debug)]
pub enum DomainError {
    InvalidLimits,
    Saturated,
    Closed,
    SelfShutdown,
    Start(std::io::Error),
    WorkerStopped,
}
impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLimits => f.write_str("runtime domain limits exceed supported bounds"),
            Self::Saturated => f.write_str("runtime domain at capacity"),
            Self::Closed => f.write_str("runtime domain closed"),
            Self::SelfShutdown => {
                f.write_str("cannot drain a runtime domain from within its worker")
            }
            Self::Start(error) => write!(f, "runtime domain startup: {error}"),
            Self::WorkerStopped => f.write_str("runtime domain stopped without acknowledgement"),
        }
    }
}
impl std::error::Error for DomainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Start(error) => Some(error),
            _ => None,
        }
    }
}

struct Admission {
    accepting: Mutex<bool>,
    permits: Arc<Semaphore>,
}
impl Admission {
    fn close(&self) {
        // Poisoning never reopens admission.
        *self
            .accepting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    }
}
struct FenceOnExit(Arc<Admission>);
impl Drop for FenceOnExit {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A cloneable, bounded submission point. No raw runtime handle is exported.
/// A permit covers the lifetime of the submitted future, including cancellation.
#[derive(Clone)]
pub struct DomainHandle {
    runtime: Handle,
    admission: Arc<Admission>,
    thread: ThreadId,
}

impl DomainHandle {
    pub fn is_accepting(&self) -> bool {
        self.admission.accepting.lock().is_ok_and(|gate| *gate)
    }

    /// Reject on saturation instead of accumulating an unbounded queue.
    /// The caller can await the real Tokio join handle from another runtime.
    pub fn try_spawn<F, T>(&self, future: F) -> Result<JoinHandle<T>, DomainError>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let gate = self
            .admission
            .accepting
            .lock()
            .map_err(|_| DomainError::Closed)?;
        if !*gate {
            return Err(DomainError::Closed);
        }
        let permit = Arc::clone(&self.admission.permits)
            .try_acquire_owned()
            .map_err(|_| DomainError::Saturated)?;
        // Tokio never synchronously polls spawn. Keep the short gate until
        // admission is recorded, so shutdown cannot race ahead of this spawn.
        let work = self.runtime.spawn(async move {
            let _permit = permit;
            future.await
        });
        drop(gate);
        Ok(work)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Running,
    Drain,
    Abort,
}

/// One dedicated OS thread driving a current-thread Tokio runtime. Construct
/// during host bootstrap, not from a render callback. Blocking work has an
/// explicitly limited pool. This is not a CPU affinity or cgroup boundary.
///
/// Only submitted futures participate in draining; work that deliberately
/// detaches children must arrange its own join and cancellation. The runtime
/// owner must remain outside its submitted work. Do not treat Drop as a
/// reliable way to finalize durable jobs or kill external processes.
pub struct RuntimeDomain {
    handle: DomainHandle,
    stop: watch::Sender<Stop>,
    stopped: Option<oneshot::Receiver<()>>,
    stopped_cleanly: bool,
}

impl RuntimeDomain {
    pub fn start(
        name: NamespaceSegment,
        in_flight: NonZeroU32,
        blocking_threads: NonZeroU32,
    ) -> Result<Self, DomainError> {
        if in_flight.get() > MAX_IN_FLIGHT || blocking_threads.get() > MAX_BLOCKING_THREADS {
            return Err(DomainError::InvalidLimits);
        }
        let admission = Arc::new(Admission {
            accepting: Mutex::new(true),
            permits: Arc::new(Semaphore::new(in_flight.get() as usize)),
        });
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (stop, mut stop_rx) = watch::channel(Stop::Running);
        let (stopped_tx, stopped) = oneshot::channel();
        let worker_admission = Arc::clone(&admission);
        thread::Builder::new()
            .name(format!("harw-{}", name.as_str()))
            .spawn(move || {
                let _fence = FenceOnExit(Arc::clone(&worker_admission));
                let runtime = match Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(blocking_threads.get() as usize)
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx
                    .send(Ok((runtime.handle().clone(), thread::current().id())))
                    .is_err()
                {
                    return;
                }
                runtime.block_on(async {
                    loop {
                        let command = *stop_rx.borrow_and_update();
                        match command {
                            Stop::Abort => break,
                            Stop::Running => {
                                if stop_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                            Stop::Drain => {
                                // Closing the gate precedes this signal. Every accepted
                                // task holds one permit until it has completed or dropped.
                                // Explicit owner drop can interrupt even a pending drain.
                                tokio::select! {
                                    _drained = Arc::clone(&worker_admission.permits)
                                        .acquire_many_owned(in_flight.get()) => break,
                                    changed = stop_rx.changed() => {
                                        if changed.is_err() { break; }
                                    }
                                }
                            }
                        }
                    }
                });
                drop(runtime);
                let _ = stopped_tx.send(());
            })
            .map_err(DomainError::Start)?;
        let (runtime, thread) = ready_rx
            .recv()
            .map_err(|_| DomainError::WorkerStopped)?
            .map_err(DomainError::Start)?;
        Ok(Self {
            handle: DomainHandle {
                runtime,
                admission,
                thread,
            },
            stop,
            stopped: Some(stopped),
            stopped_cleanly: false,
        })
    }

    #[must_use]
    pub fn handle(&self) -> DomainHandle {
        self.handle.clone()
    }

    /// Close admission immediately and allow submitted work to finish.
    /// Waits for the dedicated runtime to exit. Cancelling this borrowed
    /// wait does not abort accepted tasks; call again or explicitly drop
    /// the owner to interrupt the drain.
    pub async fn shutdown(&mut self) -> Result<(), DomainError> {
        if thread::current().id() == self.handle.thread {
            return Err(DomainError::SelfShutdown);
        }
        let Some(stopped) = self.stopped.as_mut() else {
            return if self.stopped_cleanly {
                Ok(())
            } else {
                Err(DomainError::WorkerStopped)
            };
        };
        self.handle.admission.close();
        // An identical Drain command is harmless when a previous wait was
        // cancelled. If the worker already ended, its receipt decides.
        let _ = self.stop.send(Stop::Drain);
        let result = stopped.await.map_err(|_| DomainError::WorkerStopped);
        self.stopped = None;
        self.stopped_cleanly = result.is_ok();
        result
    }
}

impl Drop for RuntimeDomain {
    fn drop(&mut self) {
        self.handle.admission.close();
        if self.stopped.is_some() {
            let _ = self.stop.send(Stop::Abort);
        }
        // Never join the worker on the caller's thread, especially not TUI.
        // Its runtime is dropped on its own OS thread.
    }
}
