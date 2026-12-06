//! A value with a change generation and one waiting task.

use std::cell::Cell;
use std::cell::Ref;
use std::cell::RefCell;
use std::cell::RefMut;
use std::rc::Rc;

use crate::spool::ConsumerWake;
use crate::utils::Generation;

/// A value, a change generation and the one task waiting for changes.
///
/// The generation is the truth a watcher compares; waking it is only an
/// optimization, so a wake that arrives between a check and a park costs a poll
/// rather than a lost change.
pub struct Watch<T> {
    value: RefCell<T>,
    generation: Cell<Generation>,
    wake: RefCell<Option<Rc<ConsumerWake>>>,
}

impl<T> Watch<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: RefCell::new(value),
            generation: Cell::new(Generation::default()),
            wake: RefCell::new(None),
        }
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        self.value.borrow()
    }

    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.value.borrow_mut()
    }

    /// Announce that the value changed: bump the generation and wake the
    /// subscriber.
    pub fn changed(&self) {
        let mut generation = self.generation.get();
        generation.bump();
        self.generation.set(generation);
        if let Some(wake) = self.wake.borrow().as_ref() {
            wake.wake();
        }
    }

    pub const fn generation(&self) -> Generation {
        self.generation.get()
    }

    pub fn subscribe(&self, wake: &Rc<ConsumerWake>) {
        *self.wake.borrow_mut() = Some(Rc::clone(wake));
    }
}
