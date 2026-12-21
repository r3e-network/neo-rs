//! Page-locked, zeroize-on-drop secret byte buffer (`VirtualLock` / `mlock`).
//!
//! Keeps sensitive key material (such as P-256 validator private keys) in a
//! dedicated OS memory page pinned against paging/swap whenever the OS quota
//! permits, and guarantees volatile zeroization before unlocking and freeing
//! the page on drop.
//!
//! # Unsafe Scope
//!
//! This module is the **only** file in `neo-wallets` permitted to use `unsafe`
//! (`#![deny(unsafe_code)]` remains active across the rest of the crate, and
//! `signer_server` stays `#![forbid(unsafe_code)]`). Every platform FFI call
//! is isolated behind documented `// SAFETY:` invariants.

#![allow(unsafe_code)]

use neo_cryptography::{Choice, ConstantTimeEq};
use std::fmt;
use std::ops::{Deref, DerefMut};
use zeroize::Zeroize;

/// Fixed-size secret byte buffer pinned in a dedicated OS page when supported.
///
/// If the host OS refuses page locking (for example, hitting the Windows
/// working-set quota during mass key generation in tests, or lacking
/// `RLIMIT_MEMLOCK` headroom), [`LockedSecret::new`] degrades gracefully: the
/// secret remains heap/page-isolated and zeroized on drop, and
/// [`LockedSecret::is_locked`] accurately reports `false`.
pub struct LockedSecret<const N: usize> {
    inner: PlatformSecret<N>,
}

impl<const N: usize> LockedSecret<N> {
    /// Creates a new secret buffer initialized with `bytes` and attempts to
    /// lock its backing OS page(s) in RAM.
    #[must_use]
    pub fn new(bytes: [u8; N]) -> Self {
        Self {
            inner: PlatformSecret::new(bytes),
        }
    }

    /// Returns `true` if the backing memory page(s) are currently locked
    /// against swap/paging by the operating system.
    #[must_use]
    pub const fn is_locked(&self) -> bool {
        self.inner.is_locked()
    }

    /// Borrows the secret bytes without moving or copying them.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; N] {
        self.inner.as_bytes()
    }

    /// Mutably borrows the secret bytes in place.
    #[must_use]
    pub fn as_bytes_mut(&mut self) -> &mut [u8; N] {
        self.inner.as_bytes_mut()
    }
}

impl<const N: usize> Deref for LockedSecret<N> {
    type Target = [u8; N];

    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl<const N: usize> DerefMut for LockedSecret<N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_bytes_mut()
    }
}

impl<const N: usize> Clone for LockedSecret<N> {
    fn clone(&self) -> Self {
        Self::new(*self.as_bytes())
    }
}

impl<const N: usize> Zeroize for LockedSecret<N> {
    fn zeroize(&mut self) {
        self.as_bytes_mut().zeroize();
    }
}

impl<const N: usize> Drop for LockedSecret<N> {
    fn drop(&mut self) {
        // Always zeroize before unlocking or releasing the backing page.
        self.zeroize();
    }
}

impl<const N: usize> fmt::Debug for LockedSecret<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockedSecret")
            .field("len", &N)
            .field("locked", &self.is_locked())
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

impl<const N: usize> ConstantTimeEq for LockedSecret<N> {
    fn ct_eq(&self, other: &Self) -> Choice {
        self.as_bytes().ct_eq(other.as_bytes())
    }
}

impl<const N: usize> PartialEq for LockedSecret<N> {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other).into()
    }
}

impl<const N: usize> Eq for LockedSecret<N> {}

#[cfg(all(windows, not(miri)))]
mod platform {
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};
    use zeroize::Zeroize;

    const MEM_COMMIT: u32 = 0x0000_1000;
    const MEM_RESERVE: u32 = 0x0000_2000;
    const MEM_RELEASE: u32 = 0x0000_8000;
    const PAGE_READWRITE: u32 = 0x04;
    const WINDOWS_PAGE_SIZE: usize = 4096;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            lp_address: *mut c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;
        fn VirtualLock(lp_address: *mut c_void, dw_size: usize) -> i32;
        fn VirtualUnlock(lp_address: *mut c_void, dw_size: usize) -> i32;
        fn VirtualFree(lp_address: *mut c_void, dw_size: usize, dw_free_type: u32) -> i32;
    }

    /// Dedicated `VirtualAlloc` region pinned with `VirtualLock`.
    pub(super) struct PlatformSecret<const N: usize> {
        ptr: NonNull<[u8; N]>,
        alloc_len: usize,
        locked: bool,
    }

    // SAFETY: `PlatformSecret` exclusively owns its dedicated OS allocation with
    // no interior mutability or shared aliases.
    unsafe impl<const N: usize> Send for PlatformSecret<N> {}
    // SAFETY: Shared references only allow immutable reads of `[u8; N]`.
    unsafe impl<const N: usize> Sync for PlatformSecret<N> {}

    impl<const N: usize> PlatformSecret<N> {
        pub(super) fn new(mut bytes: [u8; N]) -> Self {
            if N == 0 {
                return Self {
                    ptr: NonNull::dangling(),
                    alloc_len: 0,
                    locked: false,
                };
            }
            let alloc_len = N
                .checked_add(WINDOWS_PAGE_SIZE - 1)
                .map(|v| (v / WINDOWS_PAGE_SIZE) * WINDOWS_PAGE_SIZE)
                .expect("LockedSecret size overflow");
            // SAFETY: Requesting a fresh committed RW page region from kernel32.
            let raw = unsafe {
                VirtualAlloc(
                    ptr::null_mut(),
                    alloc_len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            let ptr =
                NonNull::new(raw.cast::<[u8; N]>()).expect("VirtualAlloc failed for LockedSecret");
            // SAFETY: `raw` is non-null, page-aligned, writable, and at least `N` bytes.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr().cast::<u8>(), N);
            }
            // Scrub the stack source copy immediately.
            bytes.zeroize();
            // SAFETY: `raw` points to a valid committed region of `alloc_len` bytes.
            let locked = unsafe { VirtualLock(raw, alloc_len) != 0 };
            Self {
                ptr,
                alloc_len,
                locked,
            }
        }

        pub(super) const fn is_locked(&self) -> bool {
            self.locked
        }

        pub(super) const fn as_bytes(&self) -> &[u8; N] {
            if N == 0 {
                // SAFETY: Zero-sized arrays require no dereferenced storage.
                return unsafe { NonNull::<[u8; N]>::dangling().as_ref() };
            }
            // SAFETY: `self.ptr` remains valid and exclusively owned until `Drop`.
            unsafe { self.ptr.as_ref() }
        }

        pub(super) fn as_bytes_mut(&mut self) -> &mut [u8; N] {
            if N == 0 {
                // SAFETY: Zero-sized arrays require no dereferenced storage.
                return unsafe { NonNull::<[u8; N]>::dangling().as_mut() };
            }
            // SAFETY: `&mut self` guarantees exclusive access until return.
            unsafe { self.ptr.as_mut() }
        }
    }

    impl<const N: usize> Drop for PlatformSecret<N> {
        fn drop(&mut self) {
            if self.alloc_len == 0 {
                return;
            }
            // Defense-in-depth volatile scrub in case `PlatformSecret` is ever dropped directly.
            self.as_bytes_mut().zeroize();
            let raw = self.ptr.as_ptr().cast::<c_void>();
            if self.locked {
                // SAFETY: Region was successfully locked with matching `(raw, alloc_len)`.
                unsafe {
                    let _ = VirtualUnlock(raw, self.alloc_len);
                }
            }
            // SAFETY: `raw` was returned by `VirtualAlloc`; `MEM_RELEASE` requires `dwSize = 0`.
            unsafe {
                let _ = VirtualFree(raw, 0, MEM_RELEASE);
            }
        }
    }
}

#[cfg(all(unix, not(miri)))]
mod platform {
    use std::ptr::{self, NonNull};
    use zeroize::Zeroize;

    /// Dedicated anonymous `mmap` page(s) pinned with `mlock`.
    pub(super) struct PlatformSecret<const N: usize> {
        ptr: NonNull<[u8; N]>,
        alloc_len: usize,
        locked: bool,
    }

    // SAFETY: `PlatformSecret` exclusively owns its dedicated OS mapping with
    // no interior mutability or shared aliases.
    unsafe impl<const N: usize> Send for PlatformSecret<N> {}
    // SAFETY: Shared references only allow immutable reads of `[u8; N]`.
    unsafe impl<const N: usize> Sync for PlatformSecret<N> {}

    impl<const N: usize> PlatformSecret<N> {
        pub(super) fn new(mut bytes: [u8; N]) -> Self {
            if N == 0 {
                return Self {
                    ptr: NonNull::dangling(),
                    alloc_len: 0,
                    locked: false,
                };
            }
            // SAFETY: Querying runtime page size via POSIX `sysconf`.
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let page_size = if page_size > 0 {
                page_size as usize
            } else {
                4096
            };
            let alloc_len = N
                .checked_add(page_size - 1)
                .map(|v| (v / page_size) * page_size)
                .expect("LockedSecret size overflow");
            // SAFETY: Anonymous private RW mapping of `alloc_len` page-multiple bytes.
            let raw = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    alloc_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert!(raw != libc::MAP_FAILED, "mmap failed for LockedSecret");
            let ptr = NonNull::new(raw.cast::<[u8; N]>()).expect("mmap returned null");
            // SAFETY: `raw` is non-null, page-aligned, writable, and at least `N` bytes.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr().cast::<u8>(), N);
            }
            bytes.zeroize();
            // SAFETY: `raw` is a live page-aligned mapping of `alloc_len` bytes.
            let locked = unsafe { libc::mlock(raw, alloc_len) == 0 };
            #[cfg(any(target_os = "linux", target_os = "android"))]
            // SAFETY: `raw` is a valid anonymous mapping of `alloc_len` bytes.
            unsafe {
                // Best-effort exclusion from core dumps (`MADV_DONTDUMP`).
                let _ = libc::madvise(raw, alloc_len, libc::MADV_DONTDUMP);
            }
            Self {
                ptr,
                alloc_len,
                locked,
            }
        }

        pub(super) const fn is_locked(&self) -> bool {
            self.locked
        }

        pub(super) const fn as_bytes(&self) -> &[u8; N] {
            if N == 0 {
                // SAFETY: Zero-sized arrays require no dereferenced storage.
                return unsafe { NonNull::<[u8; N]>::dangling().as_ref() };
            }
            // SAFETY: `self.ptr` remains valid and exclusively owned until `Drop`.
            unsafe { self.ptr.as_ref() }
        }

        pub(super) fn as_bytes_mut(&mut self) -> &mut [u8; N] {
            if N == 0 {
                // SAFETY: Zero-sized arrays require no dereferenced storage.
                return unsafe { NonNull::<[u8; N]>::dangling().as_mut() };
            }
            // SAFETY: `&mut self` guarantees exclusive access until return.
            unsafe { self.ptr.as_mut() }
        }
    }

    impl<const N: usize> Drop for PlatformSecret<N> {
        fn drop(&mut self) {
            if self.alloc_len == 0 {
                return;
            }
            self.as_bytes_mut().zeroize();
            let raw = self.ptr.as_ptr().cast::<libc::c_void>();
            if self.locked {
                // SAFETY: Mapping was locked with matching `(raw, alloc_len)`.
                unsafe {
                    let _ = libc::munlock(raw, self.alloc_len);
                }
            }
            // SAFETY: Mapping was allocated by `mmap` with exact length `alloc_len`.
            unsafe {
                let _ = libc::munmap(raw, self.alloc_len);
            }
        }
    }
}

#[cfg(any(miri, not(any(windows, unix))))]
mod platform {
    use zeroize::Zeroize;

    /// Pure-Rust zeroized fallback for `wasm32` and Miri execution.
    pub(super) struct PlatformSecret<const N: usize> {
        bytes: [u8; N],
    }

    impl<const N: usize> PlatformSecret<N> {
        pub(super) fn new(mut bytes: [u8; N]) -> Self {
            let copy = bytes;
            bytes.zeroize();
            Self { bytes: copy }
        }

        pub(super) const fn is_locked(&self) -> bool {
            false
        }

        pub(super) const fn as_bytes(&self) -> &[u8; N] {
            &self.bytes
        }

        pub(super) fn as_bytes_mut(&mut self) -> &mut [u8; N] {
            &mut self.bytes
        }
    }

    impl<const N: usize> Drop for PlatformSecret<N> {
        fn drop(&mut self) {
            self.bytes.zeroize();
        }
    }
}

use platform::PlatformSecret;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_secret_preserves_bytes_clones_and_zeroizes() {
        let secret = LockedSecret::new([0xABu8; 32]);
        assert_eq!(secret.as_bytes(), &[0xABu8; 32]);
        assert_eq!(secret.len(), 32);

        let mut cloned = secret.clone();
        assert_eq!(secret, cloned);
        assert_ne!(
            secret.as_bytes().as_ptr(),
            cloned.as_bytes().as_ptr(),
            "clone must occupy its own isolated backing page"
        );
        cloned.zeroize();
        assert_eq!(cloned.as_bytes(), &[0u8; 32]);
        assert_eq!(secret.as_bytes(), &[0xABu8; 32]);

        let dbg = format!("{secret:?}");
        assert!(dbg.contains("REDACTED"));
        assert!(!dbg.contains("171"));

        #[cfg(all(any(windows, unix), not(miri)))]
        {
            // Confirm OS page locking works on standard dev/CI hosts.
            assert!(
                secret.is_locked(),
                "expected OS page lock to succeed for a single 4 KiB secret page"
            );
        }
    }

    #[test]
    fn locked_secret_handles_zero_length() {
        let mut empty = LockedSecret::new([]);
        assert!(!empty.is_locked());
        assert_eq!(empty.as_bytes(), &[0u8; 0]);
        empty.zeroize();
        drop(empty);
    }
}
