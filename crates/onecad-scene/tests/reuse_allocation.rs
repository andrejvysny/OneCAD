//! Unchanged mesh content is compared in place: only new content is copied into the scene.
mod support;
use onecad_scene::*;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};
use support::*;

struct LargestAllocation;
thread_local!(static LARGEST: Cell<usize> = const { Cell::new(0) });

// SAFETY: every call is forwarded unchanged to `System`; the bookkeeping allocates nothing.
unsafe impl GlobalAlloc for LargestAllocation {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.set(LARGEST.get().max(layout.size()));
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: `pointer` came from `System.alloc` with this `layout`.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: LargestAllocation = LargestAllocation;

fn largest_allocation(work: impl FnOnce()) -> usize {
    LARGEST.set(0);
    work();
    LARGEST.get()
}

#[test]
fn unchanged_content_is_reused_without_copying_its_bytes() {
    let strip: Vec<[f32; 3]> = (0..3000).map(|i| [i as f32, (i % 2) as f32, 0.0]).collect();
    let triangles: Vec<[u32; 3]> = (0..2998).map(|i| [i, i + 1, i + 2]).collect();
    let previous = body(&strip, &triangles, &[]);
    let unchanged = previous.bytes().to_vec();
    let mut changed = unchanged.clone();
    let last = changed.len() - 4; // The face name: every coordinate stays the same.
    changed[last..last + 3].copy_from_slice(b"f:9");
    let capture = |bytes: &[u8]| {
        let (id, limits) = (previous.body_id(), MeshLimits::default());
        SceneBody::new_reusing(id, 4, bytes, limits, [&previous]).unwrap()
    };

    let reused = largest_allocation(|| assert!(capture(&unchanged).shares_geometry(&previous)));
    assert!(reused < 1024, "{reused} of {} bytes", unchanged.len());
    let copied = largest_allocation(|| assert!(!capture(&changed).shares_geometry(&previous)));
    assert!(copied >= changed.len());
}
