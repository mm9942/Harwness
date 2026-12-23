//! Erneuerung der langlebigen Knotenverbindung.
//!
//! Ein Hintergrund-Task wählt den Nachfolger, solange die alte Verbindung noch
//! arbeitet, und veröffentlicht ihn auf einem `watch`-Kanal. Er sendet nichts
//! erneut und bricht keine Verbindung ab: jede Sitzung hängt sich selbst um
//! und behält bis dahin ihren eigenen Port. Ohne Erneuerungsregel (Unix-Socket)
//! wartet der Task nur, bis niemand mehr zuhört.

use std::sync::Arc;
use std::time::Duration;

use harw_protocol::SessionPort;
use harw_session_remote::RemotePort;
use tokio::sync::watch;

use crate::RemoteSource;
use crate::error::Result;

/// Der jeweils aktuelle Port, wie ihn Client und Sitzungen sehen.
pub(super) type Link = watch::Receiver<Arc<dyn SessionPort>>;

/// Obergrenze für einen Wahlversuch des Nachfolgers.
const DIAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Der veröffentlichte Port (nie über ein `await` geliehen).
pub(super) fn current(link: &Link) -> Arc<dyn SessionPort> {
    Arc::clone(&link.borrow())
}

/// Wartet auf einen neu veröffentlichten Port; abbruchsicher. Ohne Sender
/// kommt nie einer.
pub(super) async fn moved(link: &mut Link) {
    if link.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Ein Port, der nie wechselt.
#[cfg(test)]
pub(super) fn fixed(port: Arc<dyn SessionPort>) -> Link {
    watch::channel(port).1
}

/// Derselbe authentifizierte Knoten mit demselben Schlüssel. `==` taugt hier
/// nicht: es vergleicht den Geltungsbereich eines Clients, und jede neue
/// Verbindung bekommt einen eigenen.
fn same_peer(a: &RemoteSource, b: &RemoteSource) -> bool {
    a.node_id() == b.node_id() && a.key_fingerprint() == b.key_fingerprint()
}

/// Veröffentlicht `port` und erneuert ihn mit `dial`, solange ein Empfänger
/// lebt. Ein Nachfolger zählt nur, wenn er eine andere Verbindung zur selben
/// Quelle und Host-Epoche ist; sonst bleibt die alte.
pub(super) fn spawn<F, Fut>(port: RemotePort, origin: RemoteSource, dial: F) -> Link
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(RemotePort, RemoteSource)>> + Send + 'static,
{
    let mut current = Arc::new(port);
    let first: Arc<dyn SessionPort> = current.clone();
    let (updates, link) = watch::channel(first);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = updates.closed() => return,
                () = current.connection().wait_for_renewal() => {}
            }
            if current.connection().peer_revoked() {
                return;
            }
            let dialled = tokio::select! {
                () = updates.closed() => return,
                dialled = tokio::time::timeout(DIAL_TIMEOUT, dial()) => dialled,
            };
            // A shared channel answers with the old connection when its own
            // candidate failed; a second attach there would replace the live one.
            let successor = match dialled {
                Ok(Ok((next, next_origin))) => {
                    let old = current.connection();
                    let new = next.connection();
                    (!std::ptr::eq(new, old)
                        && same_peer(&next_origin, &origin)
                        && new.hello_ack().host_epoch == old.hello_ack().host_epoch
                        && new.hello_ack().granted.observe
                        && !new.route_retired())
                    .then_some(next)
                }
                _ => None,
            };
            match successor {
                Some(next) => {
                    let next = Arc::new(next);
                    updates.send_replace(next.clone());
                    current = next;
                }
                None => {
                    current.connection().renewal_failed();
                    tracing::debug!("session connection renewal failed; keeping the old one");
                }
            }
        }
    });
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_dial_of_the_same_peer_counts_and_another_key_does_not() {
        let node = |key: u8| RemoteSource::authenticated("node".to_owned(), [key; 32]);
        assert!(same_peer(&node(1), &node(1)));
        assert!(!same_peer(&node(1), &node(2)));
        assert!(!same_peer(&node(1), &RemoteSource::local()));
    }
}
