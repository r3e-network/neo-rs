//! Identity allocation for compound VM stack items.

use core::cell::Cell;
use core::sync::atomic::{AtomicUsize, Ordering};

static NEXT_STACK_ITEM_ID: AtomicUsize = AtomicUsize::new(1);

#[cfg(target_pointer_width = "64")]
const TLS_ID_BATCH: usize = 4096;

#[cfg(target_pointer_width = "64")]
thread_local! {
    static LOCAL_ID_RANGE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Generates a unique non-zero identity for compound VM stack items.
#[inline]
pub fn next_stack_item_id() -> usize {
    #[cfg(target_pointer_width = "64")]
    {
        if let Ok(id) = LOCAL_ID_RANGE.try_with(|cell| {
            let (next, end) = cell.get();
            if next < end {
                cell.set((next + 1, end));
                return next;
            }
            let base = NEXT_STACK_ITEM_ID.fetch_add(TLS_ID_BATCH, Ordering::Relaxed);
            // Guard against theoretical wraparound to 0 on 64-bit.
            if let Some(batch_end) = base.checked_add(TLS_ID_BATCH)
                && base != 0
            {
                cell.set((base + 1, batch_end));
                return base;
            }
            NEXT_STACK_ITEM_ID.fetch_add(1, Ordering::Relaxed)
        }) {
            return id;
        }
    }
    NEXT_STACK_ITEM_ID.fetch_add(1, Ordering::Relaxed)
}
