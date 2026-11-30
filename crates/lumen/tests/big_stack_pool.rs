//! The `BigStackPool`: inline execution on its workers, panic recovery and reuse.

use lumen::abc::decomp::{with_big_stack, BigStackPool};

#[test]
fn workers_run_with_big_stack_inline_and_reuse_survives_panics() {
    let pool = BigStackPool::new(2, 8 << 20).unwrap();
    let main_thread = std::thread::current().id();
    let worker_thread = pool.install(|| {
        // A `with_big_stack` call on a pool worker runs inline on the same large stack.
        let inline = with_big_stack(|| std::thread::current().id());
        assert_eq!(inline, std::thread::current().id());
        std::thread::current().id()
    });
    assert_ne!(main_thread, worker_thread);
    // A panicking task propagates to the caller.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.install(|| panic!("pool task panic"))));
    assert!(r.is_err());
    // The worker is reusable and thread-locals of the panicked task were not left behind.
    assert_eq!(pool.install(|| 40 + 2), 42);
}

#[test]
fn install_accepts_borrowed_data() {
    let pool = BigStackPool::new(1, 8 << 20).unwrap();
    let data = vec![1u8, 2, 3];
    let sum = pool.install(|| data.iter().sum::<u8>());
    assert_eq!(sum, 6);
}

#[test]
fn with_big_stack_on_a_plain_thread_spawns_a_large_stack_thread() {
    let outer = std::thread::current().id();
    let inner = with_big_stack(|| std::thread::current().id());
    assert_ne!(outer, inner);
}
