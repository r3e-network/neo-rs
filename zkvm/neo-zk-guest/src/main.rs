//! Bare-metal `#![no_std]` `#![no_main]` `riscv32im-unknown-none-elf` zkVM guest binary.
//!
//! Reads a length-prefixed `NZKI` input frame from `_input_start`, runs
//! [`neo_zk_guest::prove_transition`], writes `(status_u32_le, journal_len_u32_le, journal[112])`
//! to `_output_start`, and halts cleanly.

#![no_std]
#![no_main]

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use neo_zk_guest::prove_any_transition;

const HEAP_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 0x0080_0000 - 4;
const STATUS_OK: u32 = 0;
const STATUS_ERR: u32 = 1;

#[repr(C, align(16))]
struct GuestHeap {
    buf: UnsafeCell<[u8; HEAP_BYTES]>,
    offset: UnsafeCell<usize>,
}

// SAFETY: Bare-metal RV32IM zkVM guest executes strictly single-hart with zero interrupts.
unsafe impl Sync for GuestHeap {}

#[global_allocator]
static ALLOCATOR: GuestHeap = GuestHeap {
    buf: UnsafeCell::new([0u8; HEAP_BYTES]),
    offset: UnsafeCell::new(0),
};

// SAFETY: Monotonic bump allocator honoring `layout.align()` on actual pointer
// addresses and `HEAP_BYTES` ceiling without materializing aliasing `&mut`.
unsafe impl GlobalAlloc for GuestHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(1);
        let size = layout.size();
        let base = self.buf.get().cast::<u8>();
        let base_addr = base as usize;
        let cur = unsafe { *self.offset.get() };
        let Some(cur_addr) = base_addr.checked_add(cur) else {
            return core::ptr::null_mut();
        };
        let aligned_addr = match cur_addr.checked_add(align - 1) {
            Some(v) => v & !(align - 1),
            None => return core::ptr::null_mut(),
        };
        let aligned_off = aligned_addr - base_addr;
        let Some(next) = aligned_off.checked_add(size) else {
            return core::ptr::null_mut();
        };
        if next > HEAP_BYTES {
            return core::ptr::null_mut();
        }
        unsafe {
            *self.offset.get() = next;
            base.add(aligned_off)
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

unsafe extern "C" {
    static _input_start: u8;
    static mut _output_start: u8;
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    halt_forever()
}

#[inline(never)]
fn halt_forever() -> ! {
    #[cfg(target_arch = "riscv32")]
    unsafe {
        // Standard bare-metal RV32IM trap/halt sentinel.
        core::arch::asm!("unimp", options(noreturn));
    }
    #[cfg(not(target_arch = "riscv32"))]
    loop {
        core::hint::spin_loop();
    }
}

/// Bare-metal RISC-V entry point.
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text._start")]
pub extern "C" fn _start() -> ! {
    unsafe {
        let in_base = core::ptr::addr_of!(_input_start);
        let out_base = core::ptr::addr_of_mut!(_output_start);
        let len_bytes = core::slice::from_raw_parts(in_base, 4);
        let input_len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        if input_len > MAX_INPUT_BYTES {
            out_base.copy_from_nonoverlapping(STATUS_ERR.to_le_bytes().as_ptr(), 4);
            out_base
                .add(4)
                .copy_from_nonoverlapping(0u32.to_le_bytes().as_ptr(), 4);
            halt_forever();
        }
        let raw_input = core::slice::from_raw_parts(in_base.add(4), input_len);

        match prove_any_transition(raw_input) {
            Ok(journal) => {
                out_base
                    .copy_from_nonoverlapping(STATUS_OK.to_le_bytes().as_ptr(), 4);
                out_base
                    .add(4)
                    .copy_from_nonoverlapping((journal.len() as u32).to_le_bytes().as_ptr(), 4);
                out_base
                    .add(8)
                    .copy_from_nonoverlapping(journal.as_ptr(), journal.len());
            }
            Err(_) => {
                out_base
                    .copy_from_nonoverlapping(STATUS_ERR.to_le_bytes().as_ptr(), 4);
                out_base
                    .add(4)
                    .copy_from_nonoverlapping(0u32.to_le_bytes().as_ptr(), 4);
            }
        }
    }
    halt_forever()
}
