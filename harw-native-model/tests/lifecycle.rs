use harw_digest::ContentDigest;
use harw_native_model::{Cancellation, Engine, Error, NativeModel, PackagePin, Status};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};
const W: &[u8] = b"synthetic-model-weights-v1";
const ABI: &[u8] = b"harw.linked/advisory/v1";
fn pin() -> PackagePin {
    PackagePin {
        weights: ContentDigest::of(W),
        interface: ContentDigest::of(ABI),
    }
}
fn scope(s: &str) -> ContentDigest {
    ContentDigest::of(s.as_bytes())
}
struct Echo(Arc<AtomicUsize>);
impl Engine for Echo {
    type Request = u8;
    type Response = u8;
    fn infer(&self, x: u8, c: &Cancellation) -> Result<u8, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if c.requested() {
            return Err(Error::Cancelled);
        }
        Ok(x + 1)
    }
}
#[test]
fn verified_package_and_scope_before_inference() {
    let m = NativeModel::<Echo>::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let s = scope("owner A");
    let other = scope("owner B");
    assert_eq!(
        m.start(pin(), ABI, b"bad", s, |_| panic!(
            "must not load wrong bytes"
        )),
        Err(Error::PackageMismatch)
    );
    assert_eq!(
        m.start(pin(), b"wrong ABI", W, s, |_| panic!(
            "must not load wrong ABI"
        )),
        Err(Error::PackageMismatch)
    );
    assert_eq!(m.status(), Status::Stopped);
    m.start(pin(), ABI, W, s, |p| {
        assert_eq!(p.weights(), W);
        Ok(Echo(calls.clone()))
    })
    .unwrap();
    assert_eq!(m.status(), Status::Ready);
    assert_eq!(m.infer(other, 3), Err(Error::ScopeMismatch));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(m.infer(s, 3), Ok(4));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        m.start(pin(), ABI, W, s, |_| panic!("no second load")),
        Err(Error::Busy)
    );
    m.stop().unwrap();
    assert_eq!(m.status(), Status::Stopped);
    assert_eq!(m.infer(s, 3), Err(Error::NotRunning));
    m.start(pin(), ABI, W, other, |_| Ok(Echo(calls.clone())))
        .unwrap();
    assert_eq!(m.infer(s, 3), Err(Error::ScopeMismatch));
}
struct Blocking {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}
impl Engine for Blocking {
    type Request = ();
    type Response = u8;
    fn infer(&self, _: (), _: &Cancellation) -> Result<u8, Error> {
        self.entered.wait();
        self.release.wait();
        Ok(42)
    }
}
#[test]
fn stop_drains_and_discards_late_model_output() {
    let m = Arc::new(NativeModel::<Blocking>::default());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let s = scope("A");
    m.start(pin(), ABI, W, s, |_| {
        Ok(Blocking {
            entered: entered.clone(),
            release: release.clone(),
        })
    })
    .unwrap();
    let worker = {
        let m = m.clone();
        std::thread::spawn(move || m.infer(s, ()))
    };
    entered.wait();
    assert_eq!(m.status(), Status::Running);
    m.stop().unwrap();
    assert_eq!(m.status(), Status::Stopping);
    assert_eq!(m.infer(s, ()), Err(Error::Busy));
    assert_eq!(
        m.start(pin(), ABI, W, s, |_| panic!("no restart while drain")),
        Err(Error::Busy)
    );
    release.wait();
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    assert_eq!(m.status(), Status::Stopped);
}

struct ObserveExternal {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
    observed: Arc<std::sync::atomic::AtomicBool>,
}
impl Engine for ObserveExternal {
    type Request = ();
    type Response = u8;
    fn infer(&self, _: (), cancel: &Cancellation) -> Result<u8, Error> {
        self.entered.wait();
        self.release.wait();
        self.observed.store(cancel.requested(), Ordering::Release);
        // Even a cooperative engine that mistakenly returns success may
        // not publish a result for a cancelled source ticket.
        Ok(42)
    }
}

#[test]
fn external_ticket_cancel_reaches_the_engine_and_fences_completion() {
    use std::sync::atomic::AtomicBool;
    let model = Arc::new(NativeModel::<ObserveExternal>::default());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let external = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(AtomicBool::new(false));
    let s = scope("actual work ticket");
    model.start(pin(), ABI, W, s, |_| Ok(ObserveExternal {
        entered: entered.clone(), release: release.clone(), observed: observed.clone(),
    })).unwrap();
    // A ticket already expired cannot enter the engine at all.
    assert_eq!(model.infer_pinned_cancellable(s, pin(), (), || true), Err(Error::Cancelled));
    assert_eq!(model.status(), Status::Ready);
    let worker = {
        let model = model.clone();
        let external = external.clone();
        std::thread::spawn(move || model.infer_pinned_cancellable(
            s, pin(), (), move || external.load(Ordering::Acquire),
        ))
    };
    entered.wait();
    external.store(true, Ordering::Release);
    // Cancellation does not pretend that the engine or reservation drained.
    assert_eq!(model.status(), Status::Running);
    assert_eq!(model.infer(s, ()), Err(Error::Busy));
    release.wait();
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    assert!(observed.load(Ordering::Acquire));
    assert_eq!(model.status(), Status::Ready);
    model.stop().unwrap();
    assert_eq!(model.status(), Status::Stopped);
}

#[test]
fn cancel_discard_does_not_unload_and_start_stop_during_load_is_fenced() {
    let model = Arc::new(NativeModel::<Blocking>::default());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let s = scope("A");
    model
        .start(pin(), ABI, W, s, |_| {
            Ok(Blocking {
                entered: entered.clone(),
                release: release.clone(),
            })
        })
        .unwrap();
    let run = {
        let m = model.clone();
        std::thread::spawn(move || m.infer(s, ()))
    };
    entered.wait();
    model.cancel().unwrap();
    release.wait();
    assert_eq!(run.join().unwrap(), Err(Error::Cancelled));
    assert_eq!(model.status(), Status::Ready);
    model.stop().unwrap();
    let started = Arc::new(Barrier::new(2));
    let finish = Arc::new(Barrier::new(2));
    let load = {
        let m = model.clone();
        let a = started.clone();
        let b = finish.clone();
        let x = entered.clone();
        let y = release.clone();
        std::thread::spawn(move || {
            m.start(pin(), ABI, W, s, |_| {
                a.wait();
                b.wait();
                Ok(Blocking {
                    entered: x,
                    release: y,
                })
            })
        })
    };
    started.wait();
    assert_eq!(model.status(), Status::Starting);
    model.stop().unwrap();
    assert_eq!(model.status(), Status::Stopping);
    finish.wait();
    assert_eq!(load.join().unwrap(), Err(Error::Cancelled));
    assert_eq!(model.status(), Status::Stopped);
}
struct Panicking {
    dropping: Arc<Barrier>,
    release: Arc<Barrier>,
}
impl Engine for Panicking {
    type Request = ();
    type Response = ();
    fn infer(&self, _: (), _: &Cancellation) -> Result<(), Error> {
        panic!("fixture inference panic")
    }
}
impl Drop for Panicking {
    fn drop(&mut self) {
        self.dropping.wait();
        self.release.wait();
    }
}
#[test]
fn unwind_keeps_instance_busy_until_engine_drops() {
    let m = Arc::new(NativeModel::<Panicking>::default());
    let dropping = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let s = scope("A");
    m.start(pin(), ABI, W, s, |_| {
        Ok(Panicking {
            dropping: dropping.clone(),
            release: release.clone(),
        })
    })
    .unwrap();
    let worker = {
        let m = m.clone();
        std::thread::spawn(move || m.infer(s, ()))
    };
    dropping.wait();
    let status = m.status();
    release.wait();
    assert!(worker.join().is_err());
    assert!(
        matches!(status, Status::Running | Status::Stopping),
        "early start while destructor runs: {status:?}"
    );
    assert_eq!(m.status(), Status::Stopped);
}

#[test]
fn ready_package_tracks_verified_scope_across_inference_and_reload() {
    let model = NativeModel::<Echo>::default();
    let owner = scope("owner");
    let other = scope("other");
    let calls = Arc::new(AtomicUsize::new(0));
    let zero = "0".repeat(64).parse::<ContentDigest>().unwrap();
    assert_eq!(
        model.start(pin(), ABI, W, zero, |_| panic!("empty scope")),
        Err(Error::ScopeMismatch)
    );
    assert_eq!(model.ready_package(owner), Err(Error::NotRunning));
    model.start(pin(), ABI, W, owner, |_| Ok(Echo(calls.clone()))).unwrap();
    assert_eq!(model.ready_package(other), Err(Error::ScopeMismatch));
    assert_eq!(model.ready_package(owner), Ok(pin()));
    assert_eq!(model.infer(owner, 1), Ok(2));
    assert_eq!(model.ready_package(owner), Ok(pin()));
    model.stop().unwrap();
    assert_eq!(model.ready_package(owner), Err(Error::NotRunning));
    let next = PackagePin { weights: ContentDigest::of(b"next"), ..pin() };
    model.start(next, ABI, b"next", other, |_| Ok(Echo(calls))).unwrap();
    assert_eq!(model.ready_package(other), Ok(next));
    assert_eq!(model.ready_package(owner), Err(Error::ScopeMismatch));
}

#[test]
fn pinned_inference_rejects_replaced_package_before_engine_sees_request() {
    let calls = Arc::new(AtomicUsize::new(0));
    let s = scope("same owner");
    let m = NativeModel::<Echo>::default();
    let replacement = PackagePin {
        weights: ContentDigest::of(b"replacement"),
        interface: pin().interface,
    };
    m.start(replacement, ABI, b"replacement", s, |_| Ok(Echo(calls.clone())))
        .unwrap();
    assert_eq!(m.infer_pinned(s, pin(), 3), Err(Error::PackageMismatch));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(m.status(), Status::Ready);
    assert_eq!(m.infer_pinned(s, replacement, 3), Ok(4));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
