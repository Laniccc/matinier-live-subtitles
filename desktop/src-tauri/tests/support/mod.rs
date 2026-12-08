use matinier_desktop::credentials::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Trace(Rc<RefCell<Vec<&'static str>>>);

impl Trace {
    pub fn push(&self, event: &'static str) {
        self.0.borrow_mut().push(event);
    }

    pub fn assert(&self, expected: &[&str]) {
        assert_eq!(&*self.0.borrow(), expected);
    }
}

#[derive(Clone)]
pub struct FakeStore {
    pub trace: Trace,
    pub read: Rc<Cell<Result<bool, CredentialError>>>,
    pub write: Rc<Cell<Result<(), CredentialError>>>,
    pub delete: Rc<Cell<Result<DeleteOutcome, CredentialError>>>,
}

impl FakeStore {
    pub fn new(trace: Trace) -> Self {
        Self {
            trace,
            read: Rc::new(Cell::new(Ok(true))),
            write: Rc::new(Cell::new(Ok(()))),
            delete: Rc::new(Cell::new(Ok(DeleteOutcome::Deleted))),
        }
    }
}

impl CredentialStore for FakeStore {
    fn read_for_connection(
        &mut self,
        _: &ConnectionAccess,
    ) -> Result<Option<Secret>, CredentialError> {
        self.trace.push("read");
        self.read
            .get()
            .map(|exists| exists.then(|| Secret::from_bytes(b"only-in-memory").unwrap()))
    }

    fn write(&mut self, _: &MutationAccess, _: &Secret) -> Result<(), CredentialError> {
        self.trace.push("write");
        self.write.get()
    }

    fn delete(&mut self, _: &MutationAccess) -> Result<DeleteOutcome, CredentialError> {
        self.trace.push("delete");
        self.delete.get()
    }
}

#[derive(Clone)]
pub struct FakeClock(Rc<Cell<Instant>>);
impl FakeClock {
    pub fn new() -> Self {
        Self(Rc::new(Cell::new(Instant::now())))
    }
    pub fn advance(&self, millis: u64) {
        self.0.set(self.0.get() + Duration::from_millis(millis));
    }
}
impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.0.get()
    }
}
