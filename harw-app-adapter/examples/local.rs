use harw_app_adapter::*;
struct Fixture(Dialect);
impl AppAdapter for Fixture {
    fn approved_snapshot(&self) -> Result<Snapshot, Error> {
        let label = match self.0 {
            Dialect::Browser => "Menu",
            Dialect::Reader => "Section",
        };
        Ok(Snapshot {
            source: SourceRef {
                dialect: self.0,
                document: 7,
                revision: 1,
            },
            slots: vec![TextSlot {
                id: 1,
                text: label.into(),
            }],
        })
    }
}
fn main() -> Result<(), Error> {
    for dialect in [Dialect::Browser, Dialect::Reader] {
        let snapshot = Fixture(dialect).approved_snapshot()?;
        let source = snapshot.source;
        let (host, client) = AppAdapterHost::builder(source).register_local(
            Manifest {
                major: 1,
                dialect,
                required: Operation::Preview,
            },
            true,
        )?;
        client.start(1, snapshot)?;
        println!("{dialect:?}: {:?}", host.review(1, source)?.status);
        host.revoke();
        assert_eq!(client.observe(1), Err(Error::Revoked));
    }
    Ok(())
}
