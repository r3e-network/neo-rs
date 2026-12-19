//! Compact immutable byte string for NeoVM [`StackItem::ByteString`].
//!
//! Stores up to [`VM_BYTES_INLINE_CAP`] (22) bytes inline with zero heap
//! allocation on creation or clone — covering `UInt160` addresses (20 bytes),
//! contract hashes, short storage keys, and common NEP-17 method names.
//! Longer immutable payloads share a single `Arc<[u8]>` allocation for O(1)
//! refcount clones and O(1) pointer-equality checks.
//!
//! This keeps `size_of::<VmBytes>() == 24` and `align_of::<VmBytes>() == 8`, so
//! `size_of::<StackItem>()` remains strictly 32 bytes (2 items per cache line)
//! with zero `unsafe` code.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

/// Maximum byte length stored inline in [`VmBytes`] without heap allocation.
pub const VM_BYTES_INLINE_CAP: usize = 22;

#[derive(Clone)]
enum VmBytesRepr {
    /// Inline small-string storage (`len <= VM_BYTES_INLINE_CAP`).
    Inline {
        len: u8,
        data: [u8; VM_BYTES_INLINE_CAP],
    },
    /// Reference-counted immutable storage (`len > VM_BYTES_INLINE_CAP`).
    Shared(Arc<[u8]>),
    /// Zero-copy subslice of a shared immutable buffer (e.g. VM `Script` bytecode)
    /// stored as a thin `Arc` pointer plus `(offset, len)` so `VmBytes` stays 24B.
    Slice {
        buf: Arc<Arc<[u8]>>,
        offset: u32,
        len: u32,
    },
}

/// Opaque immutable byte string backing [`crate::StackItem::ByteString`].
///
/// The backing representation enum is private so callers cannot violate
/// `len <= VM_BYTES_INLINE_CAP` or `Shared.len() > VM_BYTES_INLINE_CAP`.
#[derive(Clone)]
pub struct VmBytes(VmBytesRepr);

impl VmBytes {
    /// Returns an empty inline `VmBytes`.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self(VmBytesRepr::Inline {
            len: 0,
            data: [0u8; VM_BYTES_INLINE_CAP],
        })
    }

    /// Returns `true` when stored inline without heap allocation.
    #[inline]
    #[must_use]
    pub const fn is_inline(&self) -> bool {
        matches!(self.0, VmBytesRepr::Inline { .. })
    }

    /// Returns `true` when stored in a shared heap allocation (`Shared` or `Slice`).
    #[inline]
    #[must_use]
    pub const fn is_shared(&self) -> bool {
        matches!(self.0, VmBytesRepr::Shared(_) | VmBytesRepr::Slice { .. })
    }

    /// Constructs a `VmBytes` from a byte slice, storing inline when `len <= 22`.
    #[inline]
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Self {
        let len = bytes.len();
        if len <= VM_BYTES_INLINE_CAP {
            let mut data = [0u8; VM_BYTES_INLINE_CAP];
            data[..len].copy_from_slice(bytes);
            Self(VmBytesRepr::Inline {
                len: len as u8,
                data,
            })
        } else {
            Self(VmBytesRepr::Shared(Arc::from(bytes)))
        }
    }

    /// Constructs a `VmBytes` from a `Vec<u8>`, storing inline when `len <= 22`.
    #[inline]
    #[must_use]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        if len <= VM_BYTES_INLINE_CAP {
            let mut data = [0u8; VM_BYTES_INLINE_CAP];
            data[..len].copy_from_slice(&bytes);
            Self(VmBytesRepr::Inline {
                len: len as u8,
                data,
            })
        } else {
            Self(VmBytesRepr::Shared(Arc::from(bytes)))
        }
    }

    /// Constructs a `VmBytes` from a boxed slice, storing inline when `len <= 22`.
    #[inline]
    #[must_use]
    pub fn from_boxed_slice(bytes: Box<[u8]>) -> Self {
        let len = bytes.len();
        if len <= VM_BYTES_INLINE_CAP {
            Self::from_slice(&bytes)
        } else {
            Self(VmBytesRepr::Shared(Arc::from(bytes)))
        }
    }

    /// Constructs a `VmBytes` from an `Arc<[u8]>`, storing inline when `len <= 22`.
    #[inline]
    #[must_use]
    pub fn from_arc(bytes: Arc<[u8]>) -> Self {
        if bytes.len() <= VM_BYTES_INLINE_CAP {
            Self::from_slice(&bytes)
        } else {
            Self(VmBytesRepr::Shared(bytes))
        }
    }

    /// Constructs a `VmBytes` from a subslice of a shared buffer (`buf[offset..offset + len]`),
    /// storing inline when `len <= 22` and sharing the buffer zero-copy otherwise.
    #[inline]
    #[must_use]
    pub fn from_shared_slice(buf: &Arc<Arc<[u8]>>, offset: usize, len: usize) -> Self {
        let slice = &buf[offset..offset + len];
        if len <= VM_BYTES_INLINE_CAP {
            Self::from_slice(slice)
        } else if let (Ok(offset), Ok(len)) = (u32::try_from(offset), u32::try_from(len)) {
            Self(VmBytesRepr::Slice {
                buf: Arc::clone(buf),
                offset,
                len,
            })
        } else {
            Self(VmBytesRepr::Shared(Arc::from(slice)))
        }
    }

    /// Returns the underlying immutable byte slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            VmBytesRepr::Inline { len, data } => &data[..usize::from(*len)],
            VmBytesRepr::Shared(bytes) => bytes,
            VmBytesRepr::Slice { buf, offset, len } => {
                let start = *offset as usize;
                &buf[start..start + (*len as usize)]
            }
        }
    }

    /// Returns the byte length.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.0 {
            VmBytesRepr::Inline { len, .. } => usize::from(*len),
            VmBytesRepr::Shared(bytes) => bytes.len(),
            VmBytesRepr::Slice { len, .. } => *len as usize,
        }
    }

    /// Returns `true` when empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Materializes an owned `Vec<u8>` copy of these bytes.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    /// Fast-path equality that avoids comparing bytes for identical shared slices.
    #[inline]
    #[must_use]
    pub fn content_eq(&self, other: &Self) -> bool {
        if self.ptr_eq(other) {
            true
        } else {
            self.as_slice() == other.as_slice()
        }
    }

    /// Returns `true` when both values share the same underlying heap slice.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (VmBytesRepr::Shared(a), VmBytesRepr::Shared(b)) => Arc::ptr_eq(a, b),
            (
                VmBytesRepr::Slice {
                    buf: a,
                    offset: oa,
                    len: la,
                },
                VmBytesRepr::Slice {
                    buf: b,
                    offset: ob,
                    len: lb,
                },
            ) => Arc::ptr_eq(a, b) && oa == ob && la == lb,
            _ => false,
        }
    }
}

impl Default for VmBytes {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for VmBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for VmBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Borrow<[u8]> for VmBytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl fmt::Debug for VmBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl PartialEq for VmBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.content_eq(other)
    }
}

impl Eq for VmBytes {}

impl PartialOrd for VmBytes {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VmBytes {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        if self.ptr_eq(other) {
            Ordering::Equal
        } else {
            self.as_slice().cmp(other.as_slice())
        }
    }
}

impl Hash for VmBytes {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl PartialEq<[u8]> for VmBytes {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[u8]> for VmBytes {
    #[inline]
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_slice() == *other
    }
}

impl PartialEq<Vec<u8>> for VmBytes {
    #[inline]
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<[u8; N]> for VmBytes {
    #[inline]
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for VmBytes {
    #[inline]
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<VmBytes> for [u8] {
    #[inline]
    fn eq(&self, other: &VmBytes) -> bool {
        self == other.as_slice()
    }
}

impl PartialEq<VmBytes> for &[u8] {
    #[inline]
    fn eq(&self, other: &VmBytes) -> bool {
        *self == other.as_slice()
    }
}

impl PartialEq<VmBytes> for Vec<u8> {
    #[inline]
    fn eq(&self, other: &VmBytes) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<VmBytes> for [u8; N] {
    #[inline]
    fn eq(&self, other: &VmBytes) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<VmBytes> for &[u8; N] {
    #[inline]
    fn eq(&self, other: &VmBytes) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl From<Vec<u8>> for VmBytes {
    #[inline]
    fn from(value: Vec<u8>) -> Self {
        Self::from_vec(value)
    }
}

impl From<&Vec<u8>> for VmBytes {
    #[inline]
    fn from(value: &Vec<u8>) -> Self {
        Self::from_slice(value.as_slice())
    }
}

impl From<&[u8]> for VmBytes {
    #[inline]
    fn from(value: &[u8]) -> Self {
        Self::from_slice(value)
    }
}

impl From<Box<[u8]>> for VmBytes {
    #[inline]
    fn from(value: Box<[u8]>) -> Self {
        Self::from_boxed_slice(value)
    }
}

impl From<Arc<[u8]>> for VmBytes {
    #[inline]
    fn from(value: Arc<[u8]>) -> Self {
        Self::from_arc(value)
    }
}

impl From<String> for VmBytes {
    #[inline]
    fn from(value: String) -> Self {
        Self::from_vec(value.into_bytes())
    }
}

impl From<&str> for VmBytes {
    #[inline]
    fn from(value: &str) -> Self {
        Self::from_slice(value.as_bytes())
    }
}

impl<const N: usize> From<[u8; N]> for VmBytes {
    #[inline]
    fn from(value: [u8; N]) -> Self {
        Self::from_slice(&value)
    }
}

impl<const N: usize> From<&[u8; N]> for VmBytes {
    #[inline]
    fn from(value: &[u8; N]) -> Self {
        Self::from_slice(value.as_slice())
    }
}

impl From<VmBytes> for Vec<u8> {
    #[inline]
    fn from(value: VmBytes) -> Self {
        value.into_vec()
    }
}

impl<'a> IntoIterator for &'a VmBytes {
    type Item = &'a u8;
    type IntoIter = std::slice::Iter<'a, u8>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StackItem;
    use std::collections::hash_map::DefaultHasher;

    #[test]
    fn vm_bytes_keeps_stack_item_at_32_bytes() {
        assert_eq!(std::mem::size_of::<VmBytes>(), 24);
        assert_eq!(std::mem::align_of::<VmBytes>(), 8);
        assert_eq!(std::mem::size_of::<StackItem>(), 32);
    }

    #[test]
    fn inline_and_shared_boundary_behavior() {
        let empty = VmBytes::from_slice(&[]);
        assert!(empty.is_inline());
        assert!(empty.is_empty());

        let exact_inline = VmBytes::from_vec(vec![0xAB; VM_BYTES_INLINE_CAP]);
        assert!(exact_inline.is_inline());
        assert_eq!(exact_inline.len(), VM_BYTES_INLINE_CAP);
        assert_eq!(exact_inline, [0xAB; VM_BYTES_INLINE_CAP]);
        assert_eq!(exact_inline.clone(), exact_inline);

        let shared = VmBytes::from_vec(vec![0xCD; VM_BYTES_INLINE_CAP + 1]);
        assert!(shared.is_shared());
        let cloned = shared.clone();
        assert!(shared.ptr_eq(&cloned));
        assert_eq!(shared, cloned);
        assert_eq!(shared.into_vec(), vec![0xCD; VM_BYTES_INLINE_CAP + 1]);
    }

    #[test]
    fn hash_and_ord_match_slice() {
        for len in [0usize, 1, 20, 22, 23, 32, 64] {
            let raw: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let vm_bytes = VmBytes::from_slice(&raw);
            let mut h1 = DefaultHasher::new();
            let mut h2 = DefaultHasher::new();
            vm_bytes.hash(&mut h1);
            raw.as_slice().hash(&mut h2);
            assert_eq!(h1.finish(), h2.finish());
            assert_eq!(vm_bytes.as_slice(), raw.as_slice());
        }
        assert!(VmBytes::from_slice(b"abc") < VmBytes::from_slice(b"abd"));
    }

    #[test]
    fn shared_slice_is_zero_copy_and_preserves_equality() {
        let raw: Arc<[u8]> = (0u8..80).collect::<Vec<_>>().into();
        let handle = Arc::new(raw);
        let inline = VmBytes::from_shared_slice(&handle, 5, VM_BYTES_INLINE_CAP);
        assert!(inline.is_inline());
        assert_eq!(inline.as_slice(), &handle[5..5 + VM_BYTES_INLINE_CAP]);

        let s1 = VmBytes::from_shared_slice(&handle, 4, 33);
        let s2 = VmBytes::from_shared_slice(&handle, 4, 33);
        let s3 = VmBytes::from_shared_slice(&handle, 5, 33);
        assert!(s1.is_shared());
        assert!(s1.ptr_eq(&s2));
        assert!(!s1.ptr_eq(&s3));
        assert_eq!(s1, s2);
        assert_eq!(s1.as_slice(), &handle[4..37]);
        assert_eq!(s1, VmBytes::from_slice(&handle[4..37]));
    }
}
