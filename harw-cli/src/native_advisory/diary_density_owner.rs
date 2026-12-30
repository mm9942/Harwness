//! Concrete optional local Diary density observer over an actual admitted
//! Dream job. The CPU worker is fed an anonymous relative Diary day only, never a
//! borrowed Dream job/session, Diary text, source path, date, role or authority.
use super::{LinkedAdvice,Purpose};
use harw_native_model::{Error,NativeModel};
use harw_native_model_bridge::diary_density_cpu::{DiaryDensityCpu,DiaryDensityEmbeddings,DiaryDensityInput};
use harw_ops::dream_run::DreamFuture;
use harw_runtime::dream_run::{DreamDiaryComputeLease,DreamDiaryJob,DiaryObservationLimits,
    LocalDiaryObserver,LocalDiaryProduct};
use harw_types::ContentDigest;
use std::{sync::Arc,time::Duration};
use tokio::sync::oneshot;

/// An anonymous observation and its owner-side source commitment. Not a
/// Dream report, evidence verdict, persistent memory or permission token.
pub struct DiaryDensityResult {
    observation:ContentDigest,
    embeddings:DiaryDensityEmbeddings,
}
impl DiaryDensityResult {
    pub fn observation(&self)->ContentDigest { self.observation }
    pub fn embeddings(&self)->&DiaryDensityEmbeddings { &self.embeddings }
}

/// Trusted local consumer selected at installation. It is an observation
/// callback, not an external provider, durable write, or authorization to
/// promote a fact. Keep it bounded/non-blocking; downstream admission and
/// durable effects must have their own distinct contracts.
pub type DiaryDensityConsumer=dyn Fn(&DiaryDensityResult)->Result<(),String>+Send+Sync;

/// A concrete statically linked product. The independently selected host
/// must install a separate RuntimeDreamLauncher policy; merely linking or
/// constructing this type does not authorize source access or dispatch.
pub struct NativeDiaryDensityObserver {
    linked:Arc<LinkedAdvice<DiaryDensityCpu>>,
    product:LocalDiaryProduct,
    limits:DiaryObservationLimits,
    consumer:Arc<DiaryDensityConsumer>,
}
impl NativeDiaryDensityObserver {
    pub fn new(linked:LinkedAdvice<DiaryDensityCpu>,consumer:Arc<DiaryDensityConsumer>)
        ->Result<Self,String> {
        if linked.purpose()!=Purpose::LocalDiaryDensityEncoding {
            return Err("Fremder Diary-Modellzweck".into());
        }
        let budget=linked.diary_density_budget().ok_or("Diary-Modellbudget fehlt")?;
        let limits=DiaryObservationLimits { slots:budget.slots,max_millis:budget.max_millis,max_rows:budget.max_rows,
            max_bytes_per_file:usize::try_from(budget.max_bytes_per_file).map_err(|_| "Ungültiges Diary-Bytebudget")? };
        if !limits.valid() { return Err("Ungültiges Diary-Modellbudget".into()); }
        let convert=|pin:harw_agent_artifact::ArtifactDigest|->Result<ContentDigest,String> {
            pin.to_hex().parse().map_err(|_|"Ungültige Diary-Modellbindung".into())
        };
        let product=LocalDiaryProduct { owner:convert(linked.owner())?,release:convert(linked.release())?,
            partition:convert(linked.partition())? };
        Ok(Self { linked:Arc::new(linked),product,limits,consumer })
    }
}

/// Runs only after the actual source owner rechecks a queued worker's
/// observation. Always stop/drop the native engine before returning its
/// non-cloneable physical lease. No source entries or job store cross this boundary.
fn run_cpu(linked:&LinkedAdvice<DiaryDensityCpu>,observation:ContentDigest,
    input:DiaryDensityInput,lease:&DreamDiaryComputeLease)->Result<DiaryDensityEmbeddings,Error> {
    let abort=lease.abort_probe();
    if abort() { return Err(Error::Cancelled); }
    let package=linked.package_pin();
    let factory=linked.factory();
    let model=NativeModel::<DiaryDensityCpu>::default();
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

impl LocalDiaryObserver for NativeDiaryDensityObserver {
    fn product(&self)->LocalDiaryProduct { self.product }
    fn limits(&self)->DiaryObservationLimits { self.limits }

    fn observe<'a>(&'a self,source:&'a DreamDiaryJob<'_>)->DreamFuture<'a,Result<(),String>> {
        Box::pin(async move {
            if source.product()!=self.product { return Err("Diary-Produktbindung stimmt nicht".into()); }
            let mut reservation=source.reserve(self.limits).map_err(|why|format!("Diary-Reservierung: {why:?}"))?;
            let runtime=tokio::runtime::Handle::try_current().map_err(|_|"Keine lokale Diary-Runtime")?;
            let observation=reservation.revision();
            let features=reservation.input();
            let input=DiaryDensityInput::new(features.rows(),*features.triggers(),
                *features.transitions(),*features.gaps()).ok_or("Ungültige anonyme Diary-Projektion")?;
            let lease=reservation.take_compute().ok_or("Diary-Reservierung nicht aktuell")?;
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
                        return Err("Diary-CPU-Budget überschritten".into());
                    }
                    _=pulse.tick()=>{
                        if !reservation.live() {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Diary-Job oder Freigabe nicht mehr aktuell".into());
                        }
                    }
                    ready=&mut ready_rx, if !authorized=>{
                        if ready.is_err() || !reservation.current()
                            || go.take().is_none_or(|sender|sender.send(()).is_err()) {
                            reservation.cancel();
                            drop(go.take());
                            let _=(&mut worker).await;
                            return Err("Diary-Quellrevision vor Modellstart verändert".into());
                        }
                        authorized=true;
                    }
                    done=&mut worker=>{
                        break done.map_err(|_|"Diary-CPU-Worker nicht abgeschlossen")?;
                    }
                }
            };
            // Worker returned its physical slot only after stop/drop. A
            // dropped observer future would have signalled cancellation
            // through the reservation's Drop; the worker still owns its slot
            // through actual cleanup even if its JoinHandle is abandoned.
            let embeddings=result.map_err(|_|"Diary-CPU-Verarbeitung fehlgeschlagen")?;
            if !authorized || !reservation.accepts(&lease) { return Err("Diary-Ergebnis veraltet".into()); }
            (self.consumer)(&DiaryDensityResult { observation,embeddings })?;
            // The required original Dream contract accepts only a returned
            // physical lease and exact post-consumer source readback.
            reservation.finish(lease)
        })
    }
}
