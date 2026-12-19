/// Implements `Display` for a type by formatting its byte representation as hex.
///
/// The second argument is a field name whose value is a byte container
/// (`Vec<u8>`, `&[u8]`, etc.). Each byte is written as a two-digit
/// lowercase hex pair (e.g. `0a`).
///
/// # Example
///
/// ```rust,ignore
/// impl_display_hex!(MyType, data);
/// ```
#[macro_export]
macro_rules! impl_display_hex {
    ($type:ty, $field:ident) => {
        impl ::core::fmt::Display for $type {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                for byte in &self.$field {
                    ::core::write!(f, "{byte:02x}")?;
                }
                ::core::result::Result::Ok(())
            }
        }
    };
}

// === Macros migrated from neo-core ===

/// Implements ordering traits (`PartialOrd`, `Ord`) based on field comparison order.
///
/// # Example
///
/// ```rust,ignore
/// impl_ord_by_fields!(MyStruct, field1, field2, field3);
/// ```
#[macro_export]
macro_rules! impl_ord_by_fields {
    ($type:ty, $($field:ident),+ $(,)?) => {
        impl PartialOrd for $type {
            fn partial_cmp(&self, other: &Self) -> Option<::core::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $type {
            fn cmp(&self, other: &Self) -> ::core::cmp::Ordering {
                $(
                    match self.$field.cmp(&other.$field) {
                        ::core::cmp::Ordering::Equal => {}
                        ord => return ord,
                    }
                )+
                ::core::cmp::Ordering::Equal
            }
        }
    };
}

/// Implements `Default` for a struct by calling `Self::new()`.
///
/// # Example
///
/// ```rust,ignore
/// impl_default_via_new!(MyStruct);
/// ```
#[macro_export]
macro_rules! impl_default_via_new {
    ($type:ty) => {
        impl Default for $type {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}
