use super::*;

#[test]
fn optional_channels_preserve_control_capacity_and_share_the_revocation_table()
-> Result<(), Box<dyn std::error::Error>> {
    let table = LiveConnections::new();
    let owner = DeviceId::try_from_str("owner")?;
    let peer = DeviceId::try_from_str("peer")?;
    let open = |lane| table.register_channel(ConnectionId::next(), owner.clone(), lane);
    let sibling = table
        .register_channel(ConnectionId::next(), peer, ClientChannel::JobEvents)
        .ok_or("missing sibling")?;
    let mut listeners = Vec::new();
    for channel in [
        ClientChannel::SessionQuery,
        ClientChannel::Attachments,
        ClientChannel::Library,
        ClientChannel::JobEvents,
    ] {
        for _ in 0..2 {
            listeners.push(open(channel).ok_or("optional channel denied too early")?);
        }
        assert!(open(channel).is_none());
    }
    assert!(open(ClientChannel::Files).is_none());
    listeners.push(open(ClientChannel::JobControl).ok_or("missing job control reserve")?);
    assert!(open(ClientChannel::JobControl).is_none());
    listeners.push(open(ClientChannel::DodAction).ok_or("missing decision reserve")?);
    assert!(open(ClientChannel::DodAction).is_none());
    listeners.push(open(ClientChannel::Session).ok_or("missing interactive reserve")?);
    listeners.push(open(ClientChannel::Session).ok_or("missing second reserve")?);
    assert!(open(ClientChannel::Session).is_none());
    assert_eq!(table.count_for(&owner), 12);
    for sender in table.senders_for(&owner) {
        sender.send_replace(true);
    }
    assert!(listeners.iter().all(|rx| *rx.borrow()));
    assert!(!*sibling.borrow());
    Ok(())
}
