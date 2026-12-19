#![allow(unsafe_code)]
use super::{MAX_TRY_NESTING, TryFrame, TryState};
use alloc::string::{String, ToString};
#[cfg(not(target_arch = "riscv32"))]
use alloc::vec::Vec;

pub(in crate::interpreter) struct TryStack {
    #[cfg(target_arch = "riscv32")]
    frames: [core::mem::MaybeUninit<TryFrame>; MAX_TRY_NESTING],
    #[cfg(target_arch = "riscv32")]
    len: usize,
    #[cfg(not(target_arch = "riscv32"))]
    frames: Vec<TryFrame>,
}

impl TryStack {
    #[inline]
    pub(in crate::interpreter) fn new() -> Self {
        #[cfg(target_arch = "riscv32")]
        {
            Self {
                // MaybeUninit slots are valid while uninitialized. Const repeat
                // avoids assume_init on the whole array.
                frames: [const { core::mem::MaybeUninit::uninit() }; MAX_TRY_NESTING],
                len: 0,
            }
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            Self { frames: Vec::new() }
        }
    }

    #[inline]
    pub(in crate::interpreter) fn len(&self) -> usize {
        #[cfg(target_arch = "riscv32")]
        {
            self.len
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            self.frames.len()
        }
    }

    #[inline]
    pub(in crate::interpreter) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(in crate::interpreter) fn push(&mut self, frame: TryFrame) -> Result<(), String> {
        #[cfg(target_arch = "riscv32")]
        {
            let depth_count = self.frames[..self.len]
                .iter()
                // SAFETY: `frames[0..self.len]` were initialized by `push()`.
                .filter(|existing| unsafe { &*existing.as_ptr() }.call_depth == frame.call_depth)
                .count();
            if depth_count >= MAX_TRY_NESTING || self.len >= MAX_TRY_NESTING {
                return Err("TRY nesting exceeds maximum depth".to_string());
            }
            self.frames[self.len] = core::mem::MaybeUninit::new(frame);
            self.len += 1;
            Ok(())
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            let depth_count = self
                .frames
                .iter()
                .filter(|existing| existing.call_depth == frame.call_depth)
                .count();
            if depth_count >= MAX_TRY_NESTING {
                return Err("TRY nesting exceeds maximum depth".to_string());
            }
            self.frames.push(frame);
            Ok(())
        }
    }

    #[inline]
    pub(in crate::interpreter) fn pop(&mut self) -> Option<TryFrame> {
        #[cfg(target_arch = "riscv32")]
        {
            if self.len == 0 {
                return None;
            }
            self.len -= 1;
            // SAFETY: `frames[self.len]` was initialized by `push()` and
            // decrementing `self.len` transfers ownership out once.
            Some(unsafe { self.frames[self.len].assume_init_read() })
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            self.frames.pop()
        }
    }

    #[inline]
    pub(in crate::interpreter) fn last_mut(&mut self) -> Option<&mut TryFrame> {
        #[cfg(target_arch = "riscv32")]
        {
            if self.len == 0 {
                return None;
            }
            // SAFETY: `frames[self.len - 1]` was initialized by `push()` and
            // `&mut self` guarantees exclusive access.
            Some(unsafe { self.frames[self.len - 1].assume_init_mut() })
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            self.frames.last_mut()
        }
    }

    /// Find the topmost try frame that can handle an uncaught exception (either
    /// an active `Try` block, or a `Catch` block with a `Finally` handler).
    pub(in crate::interpreter) fn find_handler_index(&self) -> Option<usize> {
        for i in (0..self.len()).rev() {
            #[cfg(target_arch = "riscv32")]
            // SAFETY: `i < self.len`, so `frames[i]` was initialized by `push()`.
            let frame = unsafe { &*self.frames[i].as_ptr() };
            #[cfg(not(target_arch = "riscv32"))]
            let frame = &self.frames[i];
            match frame.state {
                TryState::Try => return Some(i),
                TryState::Catch if frame.finally_ip.is_some() => return Some(i),
                TryState::Catch | TryState::Finally => {}
            }
        }
        None
    }

    #[inline]
    pub(in crate::interpreter) fn get_mut(&mut self, index: usize) -> Option<&mut TryFrame> {
        #[cfg(target_arch = "riscv32")]
        {
            if index >= self.len {
                return None;
            }
            // SAFETY: `index < self.len`, so `frames[index]` was initialized by
            // `push()` and `&mut self` guarantees exclusive access.
            Some(unsafe { self.frames[index].assume_init_mut() })
        }
        #[cfg(not(target_arch = "riscv32"))]
        {
            self.frames.get_mut(index)
        }
    }
}
