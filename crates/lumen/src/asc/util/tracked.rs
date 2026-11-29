//! Not a Java port: records the reference-counted objects a compile makes, so that their cycles, which Java's
//! collector reclaims, can be emptied once the compile is over.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

pub struct Tracked<T>(RefCell<Option<Vec<Weak<RefCell<T>>>>>);

impl<T> Tracked<T> {
    pub const fn new() -> Self {
        Tracked(RefCell::new(None))
    }

    pub fn start(&self) {
        *self.0.borrow_mut() = Some(Vec::new());
    }

    pub fn add(&self, r: &Rc<RefCell<T>>) {
        if let Some(v) = self.0.borrow_mut().as_mut() {
            // A dead entry still holds its object's allocation, so they are dropped before the list grows.
            if v.len() == v.capacity() {
                v.retain(|w| w.strong_count() > 0);
            }
            v.push(Rc::downgrade(r));
        }
    }

    /// Puts `empty()` in place of every recorded object still alive, dropping what it held.
    pub fn release(&self, empty: impl Fn() -> T) {
        let made = self.0.borrow_mut().take().unwrap_or_default();
        for r in made.iter().filter_map(Weak::upgrade) {
            let old = std::mem::replace(&mut *r.borrow_mut(), empty());
            drop(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_frees_a_cycle() {
        struct Link(Option<Rc<RefCell<Link>>>);
        let made: Tracked<Link> = Tracked::new();
        made.start();
        let a = Rc::new(RefCell::new(Link(None)));
        let b = Rc::new(RefCell::new(Link(Some(a.clone()))));
        a.borrow_mut().0 = Some(b.clone());
        made.add(&a);
        made.add(&b);
        let (wa, wb) = (Rc::downgrade(&a), Rc::downgrade(&b));
        drop((a, b));
        assert!(wa.upgrade().is_some());
        made.release(|| Link(None));
        assert!(wa.upgrade().is_none() && wb.upgrade().is_none());
    }
}
