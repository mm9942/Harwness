//! Optional explicit local host coordinator. One real accepted response,
//! independently installed and bound Memory and Workbench products. There
//! is no synthetic ticket, second turn, permission transfer or provider call.
use super::{LinkedAdvice,LocalMemoryCpu,Purpose};
use super::local_memory_owner::{self,EncodeRefusal,ResolvedLocalMemoryBatch};
use super::workbench_density_owner::NativeWorkbenchDensityObserver;
use harw_core::turn_loop::accepted_context::{AcceptedContextPort,AcceptedContextWork};
use harw_runtime::assembly::{LocalMemoryFeatureRefusal,LocalMemoryResponsePort,LocalWorkbenchResponsePort,RuntimeAssembly,SharedDensityPortRefusal};
use std::sync::Arc;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SharedResponseRefusal {
    DifferentMailbox,
    ForeignOrRetiredTicket,
}

#[derive(Debug)]
pub enum MemoryWorkerRefusal {
    Lane(EncodeRefusal),
    Join(tokio::task::JoinError),
}

/// Separate outcomes, not an all-or-nothing transaction. Neither lane's
/// success, denial, absence or failure can substitute for the other's
/// source authority. These results have no durable effect or learning right.
pub struct AcceptedDensityOutcomes {
    pub memory:Result<ResolvedLocalMemoryBatch,MemoryWorkerRefusal>,
    pub workbench:Result<(),String>,
}

/// The host explicitly selects both verified products, then obtains the
/// one receiver and independent bindings. Policies must already be
/// installed through the respective owners.
pub fn open_shared_response_ports(assembly:&RuntimeAssembly,
    memory:&LinkedAdvice<LocalMemoryCpu>,workbench:&NativeWorkbenchDensityObserver,max_offers:u32)
    ->Result<(LocalMemoryResponsePort,LocalWorkbenchResponsePort,
        tokio::sync::mpsc::Receiver<AcceptedContextWork>),SharedDensityPortRefusal> {
    let denied=||SharedDensityPortRefusal::Memory(LocalMemoryFeatureRefusal::Denied);
    if memory.purpose()!=Purpose::LocalMemoryFeatureEncoding || memory.memory_budget().is_none() {
        return Err(denied());
    }
    let product=local_memory_owner::pin(memory).ok_or_else(denied)?;
    assembly.open_shared_local_density_port(product,workbench.product(),max_offers)
}

fn same_mailbox(first:&Arc<AcceptedContextPort>,second:&Arc<AcceptedContextPort>)
    ->Result<(),SharedResponseRefusal> {
    if !Arc::ptr_eq(first,second) { return Err(SharedResponseRefusal::DifferentMailbox); }
    Ok(())
}

async fn finish_memory(worker:Result<tokio::task::JoinHandle<
    Result<local_memory_owner::AcceptedLocalMemoryBatch,EncodeRefusal>>,EncodeRefusal>)
    ->Result<ResolvedLocalMemoryBatch,MemoryWorkerRefusal> {
    // Never use try_join or drop this handle on a Workbench-lane failure.
    // The blocking worker independently retains the original event until
    // native stop/drop. Resolve also validates every original selected row.
    worker.map_err(MemoryWorkerRefusal::Lane)?.await
        .map_err(MemoryWorkerRefusal::Join)?
        .map_err(MemoryWorkerRefusal::Lane)?
        .resolve().map_err(MemoryWorkerRefusal::Lane)
}

/// A trusted host calls this with the receiver's actual non-cloneable
/// event and the two already-bound typed ports. Linking the two products
/// is insufficient: each worker rechecks its actual root, policy, source,
/// selected revision and compute limits through its own owner. No work
/// occurs on a mismatched or retired mailbox.
pub async fn observe_accepted_density(
    assembly:Arc<RuntimeAssembly>,
    memory_port:Arc<LocalMemoryResponsePort>,
    memory_product:Arc<LinkedAdvice<LocalMemoryCpu>>,
    max_memory_facts:u8,
    workbench_port:&LocalWorkbenchResponsePort,
    workbench:&NativeWorkbenchDensityObserver,
    work:AcceptedContextWork,
)->Result<AcceptedDensityOutcomes,SharedResponseRefusal> {
    let core=memory_port.turn_port();
    same_mailbox(&core,&workbench_port.turn_port())?;
    if !core.owns(&work) || !work.is_live() {
        return Err(SharedResponseRefusal::ForeignOrRetiredTicket);
    }
    let work=Arc::new(work);
    let worker=local_memory_owner::spawn_shared_accepted_memory_worker(
        Arc::clone(&assembly),memory_port,Arc::clone(&work),memory_product,max_memory_facts);
    let (memory,workbench)=tokio::join!(
        finish_memory(worker),
        workbench.observe_accepted(&assembly,workbench_port,Arc::clone(&work)),
    );
    // The shared physical occupancy is held through both returned results
    // and their owner-side checks. An abandoned outer future cannot free
    // occupancy while a detached blocking worker still owns its Arc.
    drop(work);
    Ok(AcceptedDensityOutcomes { memory,workbench })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::SessionId;
    use std::time::Duration;

    #[test]
    fn same_session_is_not_same_mailbox()->Result<(),Box<dyn std::error::Error>> {
        let session=SessionId::new();
        let (one,_)=AcceptedContextPort::new(session.clone(),Duration::from_secs(1),1)
            .ok_or("first fixture mailbox")?;
        let (two,_)=AcceptedContextPort::new(session,Duration::from_secs(1),1)
            .ok_or("second fixture mailbox")?;
        let one=Arc::new(one);let two=Arc::new(two);
        assert_eq!(same_mailbox(&one,&Arc::clone(&one)),Ok(()));
        assert_eq!(same_mailbox(&one,&two),Err(SharedResponseRefusal::DifferentMailbox));
        Ok(())
    }

    #[tokio::test]
    async fn failed_memory_worker_does_not_short_circuit_other_lane() {
        // This is a scheduling test, not a full native/root fixture.
        // A terminal join must wait for a separate, delayed lane.
        let (send,recv)=tokio::sync::oneshot::channel::<()>();
        let task=tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _=send.send(());
        });
        let (memory,other)=tokio::join!(
            finish_memory(Err(EncodeRefusal::Admission(
                harw_runtime::assembly::LocalMemoryFeatureRefusal::Denied))),
            recv,
        );
        assert!(matches!(memory,Err(MemoryWorkerRefusal::Lane(
            EncodeRefusal::Admission(harw_runtime::assembly::LocalMemoryFeatureRefusal::Denied)))));
        assert!(other.is_ok());
        assert!(task.await.is_ok());
    }
}
