use super::MAX_VALUE_LENGTH;

#[test]
fn max_value_length_matches_csharp_trie_limit() {
    assert_eq!(MAX_VALUE_LENGTH, 131_076);
}
