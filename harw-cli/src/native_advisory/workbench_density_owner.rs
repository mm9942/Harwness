//! Concrete optional local Workbench density observer over an actual admitted
//! original accepted response. The CPU worker receives anonymous Workbench
//! counts; no source path, notes, text, identity or source authority.
use super::{LinkedAdvice,Purpose};
use harw_native_model::{Error,NativeModel};
use harw_native_model_bridge::workbench_density_cpu::{WorkbenchDensityCpu,WorkbenchDensityEmbeddings,WorkbenchDensityInput};
use harw_core::turn_loop::accepted_context::{AcceptedContextPort,AcceptedContextWork};
use harw_runtime::assembly::{RuntimeAssembly,LocalWorkbenchComputeLease,LocalWorkbenchDensityLimits,
    LocalWorkbenchDensityPolicy,LocalWorkbenchDensityRefusal,LocalWorkbenchProductPin,LocalWorkbenchResponsePort};
use harw_types::ContentDigest;
use std::{sync::Arc,time::Duration};
use tokio::sync::oneshot;

/// An anonymous observation and its owner-side source commitment. Not a
/// Dream report, evidence verdict, persistent memory or permission token.
pub struct WorkbenchDensityResult {
    observation:ContentDigest,
    embeddings:WorkbenchDensityEmbeddings,
}
impl WorkbenchDensityResult {
    pub fn observation(&self)->ContentDigest { self.observation }
    pub fn embeddings(&self)->&WorkbenchDensityEmbeddings { &self.embeddings }
}

/// Trusted local consumer selected at installation. It is an observation
/// callback, not an external provider, durable write, or authorization to
/// promote a fact. Keep it bounded/non-blocking; downstream admission and
/// durable effects must have their own distinct contracts.
pub type WorkbenchDensityConsumer=dyn Fn(&WorkbenchDensityResult)->Result<(),String>+Send+Sync;

/// A concrete statically linked product. The independently selected host
/// must install a separate RuntimeAssembly Workbench policy; merely linking or
/// constructing this type does not authorize source access or dispatch.
pub struct NativeWorkbenchDensityObserver {
    linked:Arc<LinkedAdvice<WorkbenchDensityCpu>>,
    product:LocalWorkbenchProductPin,
    limits:LocalWorkbenchDensityLimits,
    consumer:Arc<WorkbenchDensityConsumer>,
}
impl NativeWorkbenchDensityObserver {
    pub fn new(linked:LinkedAdvice<WorkbenchDensityCpu>,consumer:Arc<WorkbenchDensityConsumer>)
        ->Result<Self,String> {
        if linked.purpose()!=Purpose::LocalWorkbenchDensityEncoding {
            return Err("Fremder Workbench-Modellzweck".into());
        }
        let budget=linked.workbench_density_budget().ok_or("Workbench-Modellbudget fehlt")?;
        let limits=LocalWorkbenchDensityLimits { slots:budget.slots,max_millis:budget.max_millis,max_rows:budget.max_rows,
            max_bytes_per_file:usize::try_from(budget.max_bytes_per_file).map_err(|_| "Ungültiges Workbench-Bytebudget")? };
        if !limits.valid() { return Err("Ungültiges Workbench-Modellbudget".into()); }
        let convert=|pin:harw_agent_artifact::ArtifactDigest|->Result<ContentDigest,String> {
            pin.to_hex().parse().map_err(|_|"Ungültige Workbench-Modellbindung".into())
        };
        let product=LocalWorkbenchProductPin { owner:convert(linked.owner())?,release:convert(linked.release())?,
            partition:convert(linked.partition())? };
        Ok(Self { linked:Arc::new(linked),product,limits,consumer })
    }
}

/// Runs only after the actual source owner rechecks a queued worker's
/// observation. Always stop/drop the native engine before returning its
/// non-cloneable physical lease. No source entries or job store cross this boundary.
fn run_cpu(linked:&LinkedAdvice<WorkbenchDensityCpu>,observation:ContentDigest,
    input:WorkbenchDensityInput,lease:&LocalWorkbenchComputeLease)->Result<WorkbenchDensityEmbeddings,Error> {
    let abort=lease.abort_probe();
    if abort() { return Err(Error::Cancelled); }
    let package=linked.package_pin();
    let factory=linked.factory();
    let model=NativeModel::<WorkbenchDensityCpu>::default();
    model.start(package,factory.interface,linked.weights(),observation,|verified| {
        if abort() { return Err(Error::Cancelled); }
        let engine=(factory.construct)(verified)?;
        if abort() { return Err(Error::Cancelled); }
        Ok(engine)
    })?;
    let result=if abort() { Err(Error::Cancelled) } else {
        model.infer_pinned_cancellable(observation,package,input,lease.abort_probe())
    };
    let stopped=model.stop();
    drop(model);
    stopped?;
    let embeddings=result?;
    if abort() { return Err(Error::Cancelled); }
    Ok(embeddings)
}

impl NativeWorkbenchDensityObserver {
    pub fn product(&self)->LocalWorkbenchProductPin { self.product }
    pub fn limits(&self)->LocalWorkbenchDensityLimits { self.limits }

    pub fn install(&self,assembly:&RuntimeAssembly,policy:LocalWorkbenchDensityPolicy)
        ->Result<(),LocalWorkbenchDensityRefusal> {
        let limits=policy.limits;
        if policy.product!=self.product || limits.slots>self.limits.slots
            || limits.max_millis>self.limits.max_millis || limits.max_rows>self.limits.max_rows
            || limits.max_bytes_per_file>self.limits.max_bytes_per_file {
            return Err(LocalWorkbenchDensityRefusal::Denied);
        }
        assembly.install_local_workbench_density_policy(policy)
    }
    pub fn open_response_port(&self,assembly:&RuntimeAssembly,max_offers:u32)
        ->Result<(LocalWorkbenchResponsePort,tokio::sync::mpsc::Receiver<AcceptedContextWork>),
            LocalWorkbenchDensityRefusal> {
        assembly.open_local_workbench_response_port(self.product,max_offers)
    }
    pub fn bind_response_port(&self,assembly:&RuntimeAssembly,core:&Arc<AcceptedContextPort>)
        ->Result<LocalWorkbenchResponsePort,LocalWorkbenchDensityRefusal> {
        assembly.bind_local_workbench_response_port(self.product,core)
    }

    /// The common event is shared by Arc, never cloned/reconstructed as a
    /// second ticket. A queued or cancelled worker retains that physical
    /// original event until its actual engine and permit are cleaned up.
    pub async fn observe_accepted(&self,assembly:&RuntimeAssembly,port:&LocalWorkbenchResponsePort,
        work:Arc<AcceptedContextWork>)->Result<(),String> {
            if port.product_pin()!=self.product { return Err("Workbench-Produktbindung stimmt nicht".into()); }
            let mut reservation=assembly.reserve_accepted_local_workbench(port,&work,self.limits)
                .map_err(|why|format!("Workbench-Reservierung: {why:?}"))?;
            let runtime=tokio::runtime::Handle::try_current().map_err(|_|"Keine lokale Workbench-Runtime")?;
            let observation=reservation.revision();
            let features=reservation.features();
            let input=WorkbenchDensityInput::new(*features.presence(),
                [features.pins(),features.annotated_pins(),features.timed_pins(),features.untimed_pins()],
                *features.hypothesis_states()).ok_or("Ungültige anonyme Workbench-Projektion")?;
            let lease=reservation.take_compute().ok_or("Workbench-Reservierung nicht aktuell")?;
            let linked=Arc::clone(&self.linked);
            // A blocking executor may queue. It cannot start a factory
            // merely because the owner once read the source: the owner
            // checks the exact cohort again when the actual worker is ready.
            let (ready_tx,mut ready_rx)=oneshot::channel::<()>();
            let (go_tx,go_rx)=oneshot::channel::<()>();
            let mut go=Some(go_tx);
            let actual_ticket=Arc::clone(&work);
            let mut worker=runtime.spawn_blocking(move || {
                let _actual_ticket=actual_ticket;
                let result=if !lease.is_live() || ready_tx.send(()).is_err()
                    || go_rx.blocking_recv().is_err() || !lease.is_live() {
                    Err(Error::Cancelled)
                } else {
                    run_cpu(&linked,observation,input,&lease)
                };
                (lease,result)
            });
            let timeout=tokio::time::sleep_until(tokio::time::Instant::from_std(reservation.deadline()));
            tokio::pin!(timeout);
            let mut pulse=tokio::time::interval(Duration::from_millis(250));
            pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut authorized=false;
            let (lease,result)=loop {
                tokio::select! {
                    biased;
                    _=&mut timeout=>{
                        reservation.cancel();
                        drop(go.take());
                        let _=(&mut worker).await;
                        return Err("Workbench-CPU-Budget überschritten".into());
                    }
                    _=pulse.tick()=>{
                        if !reservation.live() {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Workbench-Round oder Freigabe nicht mehr aktuell".into());
                        }
                    }
                    ready=&mut ready_rx, if !authorized=>{
                        if ready.is_err() || !reservation.current()
                            || go.take().is_none_or(|sender|sender.send(()).is_err()) {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Workbench-Quellrevision vor Modellstart verändert".into());
                        }
                        authorized=true;
                    }
                    done=&mut worker=>{
                        break done.map_err(|_|"Workbench-CPU-Worker nicht abgeschlossen")?;
                    }
                }
            };
            // Worker returned its physical slot only after stop/drop. A
            // dropped observer future would have signalled cancellation
            // through the reservation's Drop; the worker still owns its slot
            // through actual cleanup even if its JoinHandle is abandoned.
            let embeddings=result.map_err(|_|"Workbench-CPU-Verarbeitung fehlgeschlagen")?;
            if !authorized || !reservation.accepts(&lease) { return Err("Workbench-Ergebnis veraltet".into()); }
            (self.consumer)(&WorkbenchDensityResult { observation,embeddings })?;
            reservation.finish(lease).map_err(|why|format!("Workbench-Endprüfung: {why:?}"))
    }
}
