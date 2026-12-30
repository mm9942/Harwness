//! Concrete optional local Dream feedback observer over an actual admitted
//! Dream job. The CPU worker is fed an anonymous cohort only, never a
//! borrowed Dream job/session, fact, path, transcript or authority.
use super::{LinkedAdvice,Purpose};
use harw_memory::routing::mounted_facts::DreamFeedbackFeatures;
use harw_native_model::{Error,NativeModel};
use harw_native_model_bridge::dream_feedback_cpu::{DreamFeedbackCpu,DreamFeedbackEmbeddings};
use harw_ops::dream_run::DreamFuture;
use harw_runtime::dream_run::{DreamFeedbackComputeLease,DreamFeedbackJob,DreamFeedbackLimits,
    LocalDreamFeedbackObserver,LocalDreamFeedbackProduct};
use harw_types::ContentDigest;
use std::{sync::Arc,time::Duration};
use tokio::sync::oneshot;

/// An anonymous observation and its owner-side source commitment. Not a
/// Dream report, evidence verdict, persistent memory or permission token.
pub struct DreamFeedbackResult {
    observation:ContentDigest,
    embeddings:DreamFeedbackEmbeddings,
}
impl DreamFeedbackResult {
    pub fn observation(&self)->ContentDigest { self.observation }
    pub fn embeddings(&self)->&DreamFeedbackEmbeddings { &self.embeddings }
}

/// Trusted local consumer selected at installation. It is an observation
/// callback, not an external provider, durable write, or authorization to
/// promote a fact. Keep it bounded/non-blocking; downstream admission and
/// durable effects must have their own distinct contracts.
pub type DreamFeedbackConsumer=dyn Fn(&DreamFeedbackResult)->Result<(),String>+Send+Sync;

/// A concrete statically linked product. The independently selected host
/// must install a separate RuntimeDreamLauncher policy; merely linking or
/// constructing this type does not authorize source access or dispatch.
pub struct NativeDreamFeedbackObserver {
    linked:Arc<LinkedAdvice<DreamFeedbackCpu>>,
    product:LocalDreamFeedbackProduct,
    limits:DreamFeedbackLimits,
    consumer:Arc<DreamFeedbackConsumer>,
}
impl NativeDreamFeedbackObserver {
    pub fn new(linked:LinkedAdvice<DreamFeedbackCpu>,consumer:Arc<DreamFeedbackConsumer>)
        ->Result<Self,String> {
        if linked.purpose()!=Purpose::LocalDreamFeedbackEncoding {
            return Err("Fremder Dream-Modellzweck".into());
        }
        let budget=linked.dream_feedback_budget().ok_or("Dream-Modellbudget fehlt")?;
        let limits=DreamFeedbackLimits { slots:budget.slots,max_millis:budget.max_millis,max_rows:budget.max_rows };
        if !limits.valid() { return Err("Ungültiges Dream-Modellbudget".into()); }
        let convert=|pin:harw_agent_artifact::ArtifactDigest|->Result<ContentDigest,String> {
            pin.to_hex().parse().map_err(|_|"Ungültige Dream-Modellbindung".into())
        };
        let product=LocalDreamFeedbackProduct { owner:convert(linked.owner())?,release:convert(linked.release())?,
            partition:convert(linked.partition())? };
        Ok(Self { linked:Arc::new(linked),product,limits,consumer })
    }
}

/// Runs only after the actual source owner rechecks a queued worker's
/// observation. Always stop/drop the native engine before returning its
/// non-cloneable physical lease. No facts or job store cross this boundary.
fn run_cpu(linked:&LinkedAdvice<DreamFeedbackCpu>,observation:ContentDigest,
    input:DreamFeedbackFeatures,lease:&DreamFeedbackComputeLease)->Result<DreamFeedbackEmbeddings,Error> {
    let abort=lease.abort_probe();
    if abort() { return Err(Error::Cancelled); }
    let package=linked.package_pin();
    let factory=linked.factory();
    let model=NativeModel::<DreamFeedbackCpu>::default();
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

impl LocalDreamFeedbackObserver for NativeDreamFeedbackObserver {
    fn product(&self)->LocalDreamFeedbackProduct { self.product }
    fn limits(&self)->DreamFeedbackLimits { self.limits }

    fn observe<'a>(&'a self,source:&'a DreamFeedbackJob<'_>)->DreamFuture<'a,Result<(),String>> {
        Box::pin(async move {
            if source.product()!=self.product { return Err("Dream-Produktbindung stimmt nicht".into()); }
            let mut reservation=source.reserve(self.limits).map_err(|why|format!("Dream-Reservierung: {why:?}"))?;
            let runtime=tokio::runtime::Handle::try_current().map_err(|_|"Keine lokale Dream-Runtime")?;
            let observation=reservation.revision();
            let input=reservation.input().clone();
            let lease=reservation.take_compute().ok_or("Dream-Reservierung nicht aktuell")?;
            let linked=Arc::clone(&self.linked);
            // A blocking executor may queue. It cannot start a factory
            // merely because the owner once read the source: the owner
            // checks the exact cohort again when the actual worker is ready.
            let (ready_tx,mut ready_rx)=oneshot::channel::<()>();
            let (go_tx,go_rx)=oneshot::channel::<()>();
            let mut go=Some(go_tx);
            let mut worker=runtime.spawn_blocking(move || {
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
                        return Err("Dream-CPU-Budget überschritten".into());
                    }
                    _=pulse.tick()=>{
                        if !reservation.live() {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Dream-Job oder Freigabe nicht mehr aktuell".into());
                        }
                    }
                    ready=&mut ready_rx, if !authorized=>{
                        if ready.is_err() || !reservation.current()
                            || go.take().is_none_or(|sender|sender.send(()).is_err()) {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Dream-Quellrevision vor Modellstart verändert".into());
                        }
                        authorized=true;
                    }
                    done=&mut worker=>{
                        break done.map_err(|_|"Dream-CPU-Worker nicht abgeschlossen")?;
                    }
                }
            };
            // Worker returned its physical slot only after stop/drop. A
            // dropped observer future would have signalled cancellation
            // through the reservation's Drop; the worker still owns its slot
            // through actual cleanup even if its JoinHandle is abandoned.
            let embeddings=result.map_err(|_|"Dream-CPU-Verarbeitung fehlgeschlagen")?;
            if !authorized || !reservation.accepts(&lease) { return Err("Dream-Ergebnis veraltet".into()); }
            (self.consumer)(&DreamFeedbackResult { observation,embeddings })?;
            if !reservation.accepts(&lease) { return Err("Dream-Ergebnis nach Verarbeitung veraltet".into()); }
            drop(lease);
            Ok(())
        })
    }
}
