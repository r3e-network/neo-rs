//! NEP-11 token tracker.

pub mod nep11_balance_key;
pub mod nep11_tracker;
pub mod nep11_transfer_key;

pub use nep11_balance_key::Nep11BalanceKey;
pub use nep11_tracker::Nep11Tracker;
pub use nep11_transfer_key::Nep11TransferKey;

#[cfg(test)]
mod tests {
    use super::{Nep11BalanceKey, Nep11TransferKey};
    use neo_primitives::UInt160;
    use neo_primitives::codec::{BinaryWriter, Serializable};

    fn hash(seed: u8) -> UInt160 {
        UInt160::from_bytes(&[seed; 20]).expect("valid UInt160")
    }

    fn assert_opaque_token_order<T: Ord>(make: impl Fn(Vec<u8>) -> T) {
        // Tokens are opaque byte strings. Sign, byte order and redundant zeros all matter.
        let tokens: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 1],
            &[1],
            &[1, 0],
            &[0x7f],
            &[0x80],
            &[0xff],
            &[0xff, 0xff],
        ];
        let keys: Vec<_> = tokens.iter().map(|token| make(token.to_vec())).collect();
        let set: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(set.len(), keys.len());
        assert!(set.into_iter().eq(&keys));
        for (i, left) in keys.iter().enumerate() {
            for (j, right) in keys.iter().enumerate() {
                assert_eq!(left.cmp(right), i.cmp(&j));
                assert_eq!(left.cmp(right).is_eq(), left == right);
            }
        }
    }

    #[test]
    fn nep11_balance_key_orders_opaque_token_bytes() {
        assert_opaque_token_order(|token| Nep11BalanceKey::new(hash(1), hash(2), token));
        assert!(
            Nep11BalanceKey::new(hash(1), hash(2), vec![0xff])
                < Nep11BalanceKey::new(hash(1), hash(3), vec![])
        );
    }

    #[test]
    fn nep11_transfer_key_orders_opaque_token_bytes() {
        assert_opaque_token_order(|token| Nep11TransferKey::new(hash(1), 4, hash(2), token, 7));
        assert!(
            Nep11TransferKey::new(hash(1), 4, hash(2), vec![0xff], 7)
                < Nep11TransferKey::new(hash(1), 4, hash(2), vec![], 8)
        );
    }

    #[test]
    fn nep11_key_size_matches_serialized_varbytes_boundaries() {
        for token_len in [252usize, 253] {
            let token = vec![0xAB; token_len];
            let balance = Nep11BalanceKey::new(hash(1), hash(2), token.clone());
            let transfer = Nep11TransferKey::new(hash(3), 1_716_151_234_567, hash(4), token, 7);

            let mut balance_writer = BinaryWriter::new();
            balance.serialize(&mut balance_writer).unwrap();
            let balance_bytes = balance_writer.into_bytes();
            assert_eq!(balance.size(), balance_bytes.len());

            let mut transfer_writer = BinaryWriter::new();
            transfer.serialize(&mut transfer_writer).unwrap();
            let transfer_bytes = transfer_writer.into_bytes();
            assert_eq!(transfer.size(), transfer_bytes.len());

            if token_len == 252 {
                assert_eq!(balance_bytes[40], 0xFC);
                assert_eq!(transfer_bytes[transfer.base.size()], 0xFC);
            } else {
                assert_eq!(&balance_bytes[40..43], &[0xFD, 0xFD, 0x00]);
                assert_eq!(
                    &transfer_bytes[transfer.base.size()..transfer.base.size() + 3],
                    &[0xFD, 0xFD, 0x00]
                );
            }
        }
    }
}
