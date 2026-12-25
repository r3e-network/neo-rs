/// Generates a zero-padding byte-array fixed-width unsigned integer type.
///
/// Stores little-endian bytes directly (`#[repr(transparent)]` over `[u8; N]`),
/// so `size_of::<T>() == N`, `align_of::<T>() == 1`, and `AsRef<[u8; N]>` requires
/// no `unsafe` code.
///
/// Generates: struct, new/zero/is_zero, byte conversions, Display/Debug/FromStr,
/// Ord (big-endian), From<[u8; N]>, TryFrom<&[u8]>, `TryFrom<String>`, and
/// `AsRef<[u8; N]>`.
#[macro_export]
macro_rules! uint_type {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            size = $size:expr_2021;
            size_const = $size_const:ident;
            $(#[$zero_meta:meta])*
            $zero_name:ident;
        }
    ) => {
        $(#[$meta])*
        #[repr(transparent)]
        $vis struct $name(pub(crate) [u8; $size]);

        const _: () = assert!(
            core::mem::size_of::<$name>() == $size,
            concat!(stringify!($name), " must have zero padding bytes")
        );
        const _: () = assert!(
            core::mem::align_of::<$name>() == 1,
            concat!(stringify!($name), " must have alignment 1")
        );

        $(#[$zero_meta])*
        $vis static $zero_name: $name = $name([0u8; $size]);

        impl $name {
            /// Byte length of this uint type.
            pub const LENGTH: usize = $size;

            #[inline]
            #[must_use]
            /// Returns the zero value of this uint type.
            pub const fn new() -> Self {
                Self([0u8; $size])
            }

            #[inline]
            #[must_use]
            /// Returns the zero value (`0`) of this uint type.
            pub const fn zero() -> Self {
                Self([0u8; $size])
            }

            #[inline]
            #[must_use]
            /// Returns whether this uint is equal to zero.
            pub const fn is_zero(&self) -> bool {
                let mut i = 0;
                while i < $size {
                    if self.0[i] != 0 {
                        return false;
                    }
                    i += 1;
                }
                true
            }

            #[inline]
            #[must_use]
            /// Returns the fixed-size byte array (little-endian) of this uint.
            pub const fn as_bytes(&self) -> [u8; $size] {
                self.0
            }

            #[inline]
            #[must_use]
            /// Returns a borrowed reference to the underlying little-endian bytes (zero allocation).
            pub const fn as_byte_slice(&self) -> &[u8; $size] {
                &self.0
            }

            #[inline]
            #[must_use]
            /// Returns the little-endian byte vector of this uint.
            pub fn to_bytes(&self) -> Vec<u8> {
                self.0.to_vec()
            }

            #[inline]
            /// Parses a fixed-size byte buffer into this uint, rejecting wrong lengths.
            pub fn from_bytes(value: &[u8]) -> $crate::PrimitiveResult<Self> {
                let array: [u8; $size] = value.try_into().map_err(|_| {
                    $crate::PrimitiveError::InvalidFormat {
                        message: format!("Invalid length: {}", value.len()),
                    }
                })?;
                Ok(Self(array))
            }

            /// Parses a byte span into this uint, delegating to [`Self::from_bytes`].
            pub fn try_from_span(value: &[u8]) -> $crate::PrimitiveResult<Self> {
                Self::from_bytes(value)
            }

            #[inline]
            #[must_use]
            /// Returns the fixed-size little-endian byte array of this uint.
            pub const fn to_array(&self) -> [u8; $size] {
                self.0
            }

            #[inline]
            #[must_use]
            /// Returns this uint as a fixed-size byte span (same as [`Self::to_array`]).
            pub const fn get_span(&self) -> [u8; $size] {
                self.0
            }

            #[inline]
            /// Parses a reversed-hex string into this uint type.
            pub fn parse(s: &str) -> $crate::PrimitiveResult<Self> {
                let mut result = None;
                if !Self::try_parse(s, &mut result) {
                    return Err($crate::PrimitiveError::InvalidFormat {
                        message: "Invalid format".to_string(),
                    });
                }
                match result {
                    Some(value) => Ok(value),
                    None => Err($crate::PrimitiveError::InvalidFormat {
                        message: format!("Failed to parse {}", stringify!($name)),
                    }),
                }
            }

            /// Parses a reversed-hex string into this uint, writing into `result`; returns whether parsing succeeded.
            pub fn try_parse(s: &str, result: &mut Option<Self>) -> bool {
                match $crate::uint_hex::parse_reversed_hex::<$size>(s) {
                    Ok(bytes) => {
                        *result = Some(Self(bytes));
                        true
                    }
                    Err(_) => false,
                }
            }

            #[must_use]
            /// Formats this uint as a reversed (little-endian) hex string.
            pub fn to_hex_string(&self) -> String {
                $crate::uint_hex::format_reversed_hex(self.0)
            }
        }

        impl core::fmt::Display for $name {
            #[inline]
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                $crate::uint_hex::format_reversed_hex_to_fmt(self.0, f)
            }
        }

        impl core::fmt::Debug for $name {
            #[inline]
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(concat!(stringify!($name), "("))?;
                $crate::uint_hex::format_reversed_hex_to_fmt(self.0, f)?;
                f.write_str(")")
            }
        }

        impl core::str::FromStr for $name {
            type Err = $crate::PrimitiveError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl PartialOrd for $name {
            #[inline]
            fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $name {
            #[inline]
            fn cmp(&self, other: &Self) -> core::cmp::Ordering {
                self.0.iter().rev().cmp(other.0.iter().rev())
            }
        }

        impl From<[u8; $size]> for $name {
            #[inline]
            fn from(data: [u8; $size]) -> Self {
                Self(data)
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = $crate::PrimitiveError;
            fn try_from(data: &[u8]) -> Result<Self, Self::Error> {
                Self::from_bytes(data)
            }
        }

        impl TryFrom<String> for $name {
            type Error = $crate::PrimitiveError;
            fn try_from(s: String) -> Result<Self, Self::Error> {
                Self::parse(&s)
            }
        }

        impl AsRef<[u8; $size]> for $name {
            #[inline]
            fn as_ref(&self) -> &[u8; $size] {
                &self.0
            }
        }
    };
}
