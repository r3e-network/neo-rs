use crate::codec::{IoError, IoResult, MemoryReader, Serializable, serializable::helper};

/// Extension helpers for [`MemoryReader`] mirroring
/// `Neo.Extensions.IO.MemoryReaderExtensions`.
pub trait MemoryReaderExtensions {
    /// Reads an array of optional `Serializable` values, enforcing the item count upper bound.
    fn read_nullable_array<T: Serializable + Default>(
        &mut self,
        max: usize,
    ) -> IoResult<Vec<Option<T>>>;

    /// Reads a single `Serializable` value.
    fn read_serializable<T: Serializable>(&mut self) -> IoResult<T>;

    /// Reads an array of `Serializable` values, enforcing the item count upper bound.
    fn read_serializable_array<T: Serializable>(&mut self, max: usize) -> IoResult<Vec<T>>;
}

impl MemoryReaderExtensions for MemoryReader<'_> {
    fn read_nullable_array<T: Serializable + Default>(
        &mut self,
        max: usize,
    ) -> IoResult<Vec<Option<T>>> {
        let count = usize::try_from(self.read_var_int(max as u64)?)
            .map_err(|_| IoError::invalid_data("Nullable array length overflows usize"))?;
        if count > max {
            return Err(IoError::invalid_data(format!(
                "Nullable array length {count} exceeds maximum {max}"
            )));
        }

        let mut items = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            let has_value = self.read_boolean()?;
            if has_value {
                items.push(Some(T::deserialize(self)?));
            } else {
                items.push(None);
            }
        }
        Ok(items)
    }

    fn read_serializable<T: Serializable>(&mut self) -> IoResult<T> {
        T::deserialize(self)
    }

    fn read_serializable_array<T: Serializable>(&mut self, max: usize) -> IoResult<Vec<T>> {
        helper::deserialize_array::<T>(self, max)
    }
}
