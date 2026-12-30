//! One original live response mailbox per issued root, not one independently
//! created mailbox per neural lane. Independent owners can bind the same
//! exact core mailbox; the sole receiver retains the single noncloneable
//! AcceptedContextWork ticket across all borrowed local observations.
//! A mailbox, its revision, or the shared ticket never grants a data source.

use harw_core::turn_loop::accepted_context::{AcceptedContextDrain,AcceptedContextPort,AcceptedContextWork};
use harw_types::SessionId;
use std::{sync::{Arc,Weak,Mutex},time::Duration};
use tokio::sync::mpsc;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum MailboxRefusal { Busy,Closed,Invalid }
struct RegisteredMailbox {
    port:Weak<AcceptedContextPort>,
    drain:AcceptedContextDrain,
}
enum MailboxState { Available(Option<RegisteredMailbox>),Closed }

pub(super) struct RootAcceptedMailbox(Mutex<MailboxState>);
impl Default for RootAcceptedMailbox {
    fn default()->Self { Self(Mutex::new(MailboxState::Available(None))) }
}
impl RootAcceptedMailbox {
    /// Called only after an independent product owner validates its scope.
    /// The original port is live until retired, even if its receiver is
    /// temporarily idle. A new turn may open another only after retirement.
    pub(super) fn open(&self,session:&SessionId,timeout:Duration,max_offers:u32)
        ->Result<(Arc<AcceptedContextPort>,mpsc::Receiver<AcceptedContextWork>),MailboxRefusal> {
        let mut state=self.0.try_lock().map_err(|_|MailboxRefusal::Busy)?;
        let MailboxState::Available(current)=&mut *state else { return Err(MailboxRefusal::Closed); };
        // Retirement invalidates observations but is not native cleanup.
        // Even a dropped last port handle must not hide a physically
        // outstanding accepted event from the next root mailbox.
        if current.as_ref().is_some_and(|previous|
            previous.port.upgrade().is_some_and(|port|!port.is_retired())
            // Read occupancy AFTER observing retirement. An offer that
            // crossed the previous live check already holds the token.
            || previous.drain.occupied()) {
            return Err(MailboxRefusal::Busy);
        }
        let (port,receiver)=AcceptedContextPort::new(session.clone(),timeout,max_offers).ok_or(MailboxRefusal::Invalid)?;
        let port=Arc::new(port);
        *current=Some(RegisteredMailbox {port:Arc::downgrade(&port),drain:port.drain_witness()});
        Ok((port,receiver))
    }

    /// Exact physical registry membership, not matching SessionId or an
    /// externally reconstructed response. Contention fails closed.
    pub(super) fn owns(&self,port:&Arc<AcceptedContextPort>)->bool {
        let Ok(state)=self.0.try_lock() else { return false; };
        let MailboxState::Available(Some(current))=&*state else { return false; };
        !port.is_retired() && current.port.upgrade().is_some_and(|actual|Arc::ptr_eq(&actual,port))
    }

    /// Root closure seals the whole response surface before later hooks;
    /// each independent lane still revokes its own compute permits.
    pub(super) fn close(&self) {
        let mut state=self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let MailboxState::Available(Some(current))=&*state
            && let Some(port)=current.port.upgrade() { port.close(); }
        *state=MailboxState::Closed;
    }
}

#[cfg(unix)]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SharedDensityPortRefusal {
    Memory(super::LocalMemoryFeatureRefusal),
    Workbench(super::LocalWorkbenchDensityRefusal),
    Busy,
    Closed,
    Invalid,
}

#[cfg(unix)]
impl super::RuntimeAssembly {
    /// Explicit host entry for independently installed Memory and Workbench
    /// products. The common event lasts no longer than the larger reviewed
    /// policy window and the remaining original turn. Each lane computes
    /// its shorter absolute cap from the same observation instant.
    pub fn open_shared_local_density_port(&self,memory:super::LocalMemoryProductPin,
        workbench:super::LocalWorkbenchProductPin,max_offers:u32)
        ->Result<(super::LocalMemoryResponsePort,super::LocalWorkbenchResponsePort,
            mpsc::Receiver<AcceptedContextWork>),SharedDensityPortRefusal> {
        use SharedDensityPortRefusal as E;
        let memory_window=self.local_memory_response_window(memory).map_err(E::Memory)?;
        let workbench_window=self.local_workbench_response_window(workbench).map_err(E::Workbench)?;
        let (core,receiver)=self.local_accepted_mailbox.open(&self.root_session_id,
            memory_window.max(workbench_window),max_offers).map_err(|why|match why {
                MailboxRefusal::Busy=>E::Busy,MailboxRefusal::Closed=>E::Closed,MailboxRefusal::Invalid=>E::Invalid,
            })?;
        let bind=(|| {
            let memory=self.bind_local_memory_response_port(memory,&core).map_err(E::Memory)?;
            let workbench=self.bind_local_workbench_response_port(workbench,&core).map_err(E::Workbench)?;
            Ok((memory,workbench,receiver))
        })();
        if bind.is_err() { core.close(); }
        bind
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_real_mailbox_can_be_shared_but_no_second_live_mailbox() {
        let root=RootAcceptedMailbox::default();
        let session=SessionId::new();let time=Duration::from_secs(1);
        let (first,_receiver)=root.open(&session,time,4).unwrap();
        let same=Arc::clone(&first);
        assert!(root.owns(&first)&&root.owns(&same));
        assert!(matches!(root.open(&session,time,4),Err(MailboxRefusal::Busy)));
        let (unregistered,_)=AcceptedContextPort::new(session.clone(),time,4).unwrap();
        assert!(!root.owns(&Arc::new(unregistered)));
        first.close();
        assert!(!root.owns(&first));
        let (next,_receiver)=root.open(&session,time,4).unwrap();
        assert!(root.owns(&next));
        assert!(!root.owns(&same));
        root.close();
        assert!(next.is_retired());
        assert!(!root.owns(&next));
        assert!(matches!(root.open(&session,time,4),Err(MailboxRefusal::Closed)));
    }
}
