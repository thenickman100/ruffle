use std::alloc::{GlobalAlloc, Layout, System};
use std::arch::wasm32::memory_size;

/// Grows the WebAssembly memory in larger steps than the default allocator,
/// as browsers on Windows re-commit the entire memory on every growth.
struct Allocator;

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

/// Allocates, and if that grew the memory, grows it by a further 1/16.
fn allocate(alloc: impl FnOnce() -> *mut u8) -> *mut u8 {
    let pages = memory_size(0);
    let ptr = alloc();
    if memory_size(0) != pages {
        // Freed memory stays available, as WebAssembly can't release it.
        unsafe {
            let layout = Layout::from_size_align_unchecked(pages * 4096, 1);
            let reserve = System.alloc(layout);
            if !reserve.is_null() {
                System.dealloc(reserve, layout);
            }
        }
    }
    ptr
}

// SAFETY: Every call is forwarded to `System`.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocate(|| unsafe { System.alloc(layout) })
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        allocate(|| unsafe { System.realloc(ptr, layout, new_size) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
