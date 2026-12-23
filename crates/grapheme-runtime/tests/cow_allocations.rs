//! Allocation-counting & physical COW/uniqueness proof tests (RFC-0009 Native Compilation Hardening).
//!
//! Uses a real `#[global_allocator]` counting allocator to prove physical heap-allocation
//! guarantees (not just logical JSON equivalence):
//! - Zero heap allocations for COW copy, `move`, `ref` slice borrows, and sub-slicing.
//! - In-place mutation with zero COW detach when `RC == 1` (`is_unique()`).
//! - `move` does NOT guarantee `RC == 1`: moving a shared value transfers ownership without
//!   bumping RC or allocating, and subsequent mutation COW-detaches without corrupting aliases.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use grapheme_runtime::cow::{
    CowBytes, CowList, CowMutationKind, CowRecord, CowString, CowValue,
};

struct CountingAllocator;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TRACKING.try_with(|t| {
            if t.get() {
                let _ = ALLOC_CALLS.try_with(|c| c.set(c.get() + 1));
                let _ = ALLOC_BYTES.try_with(|b| b.set(b.get() + layout.size()));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = TRACKING.try_with(|t| {
            if t.get() {
                let _ = ALLOC_CALLS.try_with(|c| c.set(c.get() + 1));
                let _ = ALLOC_BYTES.try_with(|b| b.set(b.get() + new_size));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    // Ensure thread-local CowMetrics slot is already initialized before counting.
    let _ = grapheme_runtime::cow::snapshot_cow_metrics();
    ALLOC_CALLS.with(|c| c.set(0));
    ALLOC_BYTES.with(|b| b.set(0));
    TRACKING.with(|t| t.set(true));
    let result = f();
    TRACKING.with(|t| t.set(false));
    let calls = ALLOC_CALLS.with(Cell::get);
    let bytes = ALLOC_BYTES.with(Cell::get);
    (result, calls, bytes)
}

#[test]
fn cow_copy_move_and_zero_copy_slices_perform_zero_heap_allocations() {
    let source = CowString::new("let total = count + 42");
    let expected_ptr = source.backing_ptr();

    let ((slice_text, sub_text, moved_ptr, moved_rc), allocs, bytes) = measure_allocs(|| {
        // COW copy shares backing Arc without heap allocation.
        let alias = source.cow_copy();
        assert_eq!(alias.backing_ptr(), expected_ptr);
        assert_eq!(source.strong_count(), 2);

        // Zero-copy slice borrow and sub-slicing share the exact same Arc<String> buffer.
        let full_view = source.as_slice();
        let ident = full_view.slice_ref(4, 9).expect("valid utf-8 slice");
        let sub = ident.slice_ref(0, 3).expect("valid utf-8 sub-slice");
        assert_eq!(full_view.backing_ptr(), expected_ptr);
        assert_eq!(ident.backing_ptr(), expected_ptr);
        assert_eq!(sub.backing_ptr(), expected_ptr);

        // Explicit `move` transfers ownership with zero allocations and unchanged RC.
        let rc_before_move = alias.strong_count();
        let moved = alias;
        let rc_after_move = moved.strong_count();
        assert_eq!(rc_before_move, rc_after_move);

        let slice_text = ident.as_str() == "total";
        let sub_text = sub.as_str() == "tot";
        let moved_ptr = moved.backing_ptr();
        let moved_rc = moved.strong_count();

        drop(sub);
        drop(ident);
        drop(full_view);
        drop(moved);
        (slice_text, sub_text, moved_ptr, moved_rc)
    });

    assert!(slice_text);
    assert!(sub_text);
    assert_eq!(moved_ptr, expected_ptr);
    assert_eq!(moved_rc, 5); // source + moved + full_view + ident + sub
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations for COW copy, move, and zero-copy StrSlice operations, got {allocs} ({bytes} bytes)"
    );

    // Explicit materialization (`to_owned_cow`) MUST allocate an independent buffer.
    let view = source.borrow_slice(4, 9).expect("valid slice");
    let (owned, mat_allocs, _) = measure_allocs(|| view.to_owned_cow());
    assert!(mat_allocs > 0, "to_owned_cow must allocate a fresh owned String");
    assert_eq!(owned.as_str(), "total");
    assert_ne!(owned.backing_ptr(), expected_ptr);
}

#[test]
fn cow_bytes_and_bytes_slice_are_zero_copy() {
    let raw = CowBytes::new(vec![10, 20, 30, 40, 50, 60]);
    let expected_ptr = raw.backing_ptr();

    let (ok, allocs, bytes) = measure_allocs(|| {
        let shared = raw.cow_copy();
        let view = shared.borrow_slice(0, shared.len()).expect("valid full slice");
        let sub = view.slice_ref(1, 5).expect("valid byte slice");
        let sub2 = sub.slice_ref(1, 3).expect("valid nested byte slice");
        assert_eq!(sub2.backing_ptr(), expected_ptr);
        assert_eq!(sub2.as_slice(), &[30, 40]);
        true
    });

    assert!(ok);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations for CowBytes/BytesSlice zero-copy views, got {allocs} ({bytes} bytes)"
    );
}

#[test]
fn move_does_not_guarantee_uniqueness_and_detaches_when_shared() {
    // 1. CowString: copy -> move -> mutate must COW-detach, preserving alias!
    let a = CowString::new("alpha");
    assert!(a.is_unique());
    let b = a.cow_copy();
    assert_eq!(a.strong_count(), 2);
    assert!(!a.is_unique());

    // `let c = move a`: zero heap allocations, RC stays 2 (NOT unique!).
    let (mut c, move_allocs, _) = measure_allocs(|| a);
    assert_eq!(move_allocs, 0, "move must perform 0 heap allocations");
    assert_eq!(c.strong_count(), 2, "move must not change RC when another copy exists");
    assert!(!c.is_unique(), "move does not guarantee RC == 1 uniqueness");

    let shared_ptr = b.backing_ptr();
    let kind = c.push_str_cow("!");
    assert_eq!(kind, CowMutationKind::Detached);
    assert_eq!(c.as_str(), "alpha!");
    assert_eq!(b.as_str(), "alpha", "COW detach must leave existing alias untouched");
    assert_ne!(c.backing_ptr(), shared_ptr);
    assert!(c.is_unique());
    assert!(b.is_unique());

    // 2. CowRecord: copy -> move -> mutate field detaches without mutating alias!
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("pos".to_string(), CowValue::Int(0));
    let r1 = CowRecord::new(fields);
    let r2 = r1.cow_copy();
    let (mut r3, rec_move_allocs, _) = measure_allocs(|| r1);
    assert_eq!(rec_move_allocs, 0);
    assert_eq!(r3.strong_count(), 2);
    assert!(!r3.is_unique());
    assert_eq!(r3.set_field_cow("pos", CowValue::Int(99)), CowMutationKind::Detached);
    assert_eq!(r3.get("pos"), Some(&CowValue::Int(99)));
    assert_eq!(r2.get("pos"), Some(&CowValue::Int(0)));

    // 3. CowList: copy -> move -> push detaches without mutating alias!
    let l1 = CowList::new(vec![CowValue::Int(1), CowValue::Int(2)]);
    let l2 = l1.cow_copy();
    let (mut l3, list_move_allocs, _) = measure_allocs(|| l1);
    assert_eq!(list_move_allocs, 0);
    assert!(!l3.is_unique());
    assert_eq!(l3.push_cow(CowValue::Int(3)), CowMutationKind::Detached);
    assert_eq!(l3.len(), 3);
    assert_eq!(l2.len(), 2);
}

#[test]
fn unique_bindings_mutate_in_place_with_zero_allocations() {
    // Pre-sized CowString with RC == 1 mutates in place with 0 allocations.
    let mut s_buf = String::with_capacity(64);
    s_buf.push_str("hi");
    let mut s = CowString::new(s_buf);
    let s_ptr = s.backing_ptr();
    let (kind, s_allocs, _) = measure_allocs(|| s.push_str_cow(" there"));
    assert_eq!(kind, CowMutationKind::InPlace);
    assert_eq!(s_allocs, 0, "unique String push within capacity must allocate 0 times");
    assert_eq!(s.backing_ptr(), s_ptr);
    assert_eq!(s.as_str(), "hi there");

    // Pre-populated CowRecord with RC == 1 updating an existing key in place: 0 allocations!
    let mut rec_fields = std::collections::BTreeMap::new();
    rec_fields.insert("pos".to_string(), CowValue::Int(0));
    let mut rec = CowRecord::new(rec_fields);
    let rec_ptr = rec.backing_ptr();
    let (r_kind, r_allocs, _) = measure_allocs(|| rec.set_field_cow("pos", CowValue::Int(42)));
    assert_eq!(r_kind, CowMutationKind::InPlace);
    assert_eq!(
        r_allocs, 0,
        "unique CowRecord existing-field update must allocate 0 times"
    );
    assert_eq!(rec.backing_ptr(), rec_ptr);
    assert_eq!(rec.get("pos"), Some(&CowValue::Int(42)));

    // Pre-sized CowList with RC == 1 mutates in place with 0 allocations.
    let mut v = Vec::with_capacity(16);
    v.push(CowValue::Int(1));
    let mut list = CowList::new(v);
    let l_ptr = list.backing_ptr();
    let (l_kind, l_allocs, _) = measure_allocs(|| list.push_cow(CowValue::Int(2)));
    assert_eq!(l_kind, CowMutationKind::InPlace);
    assert_eq!(l_allocs, 0, "unique CowList push within capacity must allocate 0 times");
    assert_eq!(list.backing_ptr(), l_ptr);
    assert_eq!(list.len(), 2);
}
