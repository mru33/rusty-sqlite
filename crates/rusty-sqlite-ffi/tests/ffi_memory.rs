//! ABI tests for heap accounting: the counting allocator behind
//! `sqlite3_memory_used`, `sqlite3_status` and the limit setters.

use std::ptr;

use rusty_sqlite_ffi::{
    SQLITE_MISUSE, SQLITE_OK, SQLITE_STATUS_MALLOC_COUNT, SQLITE_STATUS_MEMORY_USED, sqlite3_free,
    sqlite3_hard_heap_limit64, sqlite3_malloc, sqlite3_memory_highwater, sqlite3_memory_used,
    sqlite3_msize, sqlite3_release_memory, sqlite3_soft_heap_limit64, sqlite3_status,
    sqlite3_status64,
};

#[test]
fn allocations_are_counted() {
    const SIZE: usize = 1 << 20;
    // SAFETY: the returned allocation is freed once below.
    unsafe {
        let pointer = sqlite3_malloc(SIZE as i32);
        assert!(!pointer.is_null());
        assert_eq!(sqlite3_msize(pointer), SIZE as u64);
        assert!(sqlite3_memory_used() >= SIZE as i64);
        assert!(sqlite3_memory_highwater(0) >= SIZE as i64);
        let mut current = 0i64;
        let mut high = 0i64;
        assert_eq!(
            sqlite3_status64(SQLITE_STATUS_MEMORY_USED, &mut current, &mut high, 0),
            SQLITE_OK
        );
        assert!(current >= SIZE as i64);
        assert!(high >= current);

        let mut small_current = 0i32;
        let mut small_high = 0i32;
        assert_eq!(
            sqlite3_status(
                SQLITE_STATUS_MALLOC_COUNT,
                &mut small_current,
                &mut small_high,
                0
            ),
            SQLITE_OK
        );
        assert!(small_current >= 1);

        assert_eq!(
            sqlite3_status64(9999, &mut current, &mut high, 0),
            SQLITE_MISUSE
        );
        sqlite3_free(pointer);
    }
}

#[test]
fn limits_and_release_memory() {
    let previous_hard = sqlite3_hard_heap_limit64(64 << 20);
    assert_eq!(sqlite3_hard_heap_limit64(-1), 64 << 20);
    assert_eq!(sqlite3_hard_heap_limit64(previous_hard), 64 << 20);

    let previous_soft = sqlite3_soft_heap_limit64(32 << 20);
    assert_eq!(sqlite3_soft_heap_limit64(-1), 32 << 20);
    assert_eq!(sqlite3_soft_heap_limit64(previous_soft), 32 << 20);

    assert_eq!(sqlite3_release_memory(4096), 0);
    // A reset of the highwater mark keeps a non-negative peak.
    assert!(sqlite3_memory_highwater(1) >= 0);
    // NULL outputs are accepted.
    // SAFETY: the counters are read from the process-wide allocator.
    unsafe {
        assert_eq!(
            sqlite3_status64(
                SQLITE_STATUS_MEMORY_USED,
                ptr::null_mut(),
                ptr::null_mut(),
                0
            ),
            SQLITE_OK
        );
    }
}
