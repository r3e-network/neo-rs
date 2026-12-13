use alloc::{vec, vec::Vec};
use num_bigint::BigInt;

use super::StackValue;

#[test]
fn bytes_use_little_endian_twos_complement() {
    assert_eq!(StackValue::ByteString(vec![]).to_i128(), Some(0));
    assert_eq!(StackValue::ByteString(vec![0x7f]).to_i128(), Some(127));
    assert_eq!(StackValue::ByteString(vec![0xff]).to_i128(), Some(-1));
    assert_eq!(
        StackValue::ByteString(vec![0x00, 0x80]).to_i128(),
        Some(-32768)
    );
    assert_eq!(StackValue::ByteString(vec![0xff; 16]).to_i128(), Some(-1));
    assert_eq!(StackValue::ByteString(vec![0x00; 17]).to_i128(), None);
}

#[test]
fn integers_convert_through_the_shared_size_limit() {
    assert_eq!(StackValue::Integer(-7).to_bigint(), Some(BigInt::from(-7)));
    assert_eq!(StackValue::Boolean(true).to_bigint(), Some(BigInt::from(1)));
    assert_eq!(
        StackValue::BigInteger(vec![0xff]).to_bigint(),
        Some(BigInt::from(-1))
    );
    assert_eq!(
        StackValue::ByteString(vec![0x80]).to_bigint(),
        Some(BigInt::from(-128))
    );
    assert_eq!(
        StackValue::Buffer(vec![0x2a]).to_bigint(),
        Some(BigInt::from(42))
    );
    assert_eq!(
        StackValue::ByteString(vec![0; crate::semantics::numeric::MAX_INTEGER_SIZE + 1])
            .to_bigint(),
        None
    );
    assert_eq!(StackValue::Null.to_bigint(), None);
    assert_eq!(StackValue::Array(Vec::new()).to_bigint(), None);
}

#[test]
fn integer_encoding_uses_minimal_little_endian_twos_complement() {
    assert_eq!(super::encode_integer(0), Vec::<u8>::new());
    assert_eq!(super::encode_integer(1), vec![0x01]);
    assert_eq!(super::encode_integer(127), vec![0x7f]);
    assert_eq!(super::encode_integer(128), vec![0x80, 0x00]);
    assert_eq!(super::encode_integer(-1), vec![0xff]);
    assert_eq!(super::encode_integer(-129), vec![0x7f, 0xff]);
}

#[test]
fn stack_values_expose_stable_runtime_type_tags() {
    assert_eq!(
        StackValue::Integer(1).compact_type_tag(),
        super::COMPACT_TAG_INTEGER
    );
    assert_eq!(
        StackValue::Boolean(true).compact_type_tag(),
        super::COMPACT_TAG_BOOLEAN
    );
    assert_eq!(
        StackValue::ByteString(vec![]).compact_type_tag(),
        super::COMPACT_TAG_BYTESTRING
    );
    assert_eq!(
        StackValue::BigInteger(vec![]).compact_type_tag(),
        super::COMPACT_TAG_BIG_INTEGER
    );
    assert_eq!(
        StackValue::Array(vec![]).compact_type_tag(),
        super::COMPACT_TAG_ARRAY
    );
    assert_eq!(
        StackValue::Struct(vec![]).compact_type_tag(),
        super::COMPACT_TAG_STRUCT
    );
    assert_eq!(
        StackValue::Map(vec![]).compact_type_tag(),
        super::COMPACT_TAG_MAP
    );
    assert_eq!(StackValue::Null.compact_type_tag(), super::COMPACT_TAG_NULL);
    assert_eq!(
        StackValue::Interop(1).compact_type_tag(),
        super::COMPACT_TAG_INTEROP
    );
    assert_eq!(
        StackValue::Iterator(1).compact_type_tag(),
        super::COMPACT_TAG_ITERATOR
    );
    assert_eq!(
        StackValue::Buffer(vec![]).compact_type_tag(),
        super::COMPACT_TAG_BUFFER
    );
    assert_eq!(
        StackValue::Pointer(0).compact_type_tag(),
        super::COMPACT_TAG_POINTER
    );
}

#[test]
fn byte_string_conversion_bytes_follow_shared_stack_value_rules() {
    assert_eq!(
        StackValue::ByteString(b"neo".to_vec()).to_byte_string_bytes(),
        Some(b"neo".to_vec())
    );
    assert_eq!(
        StackValue::Buffer(b"n4".to_vec()).to_byte_string_bytes(),
        Some(b"n4".to_vec())
    );
    assert_eq!(
        StackValue::Integer(128).to_byte_string_bytes(),
        Some(vec![0x80, 0x00])
    );
    assert_eq!(
        StackValue::Boolean(true).to_byte_string_bytes(),
        Some(vec![1])
    );
    assert_eq!(
        StackValue::BigInteger(vec![0xff, 0x00]).to_byte_string_bytes(),
        Some(vec![0xff, 0x00])
    );
    assert_eq!(StackValue::Null.to_byte_string_bytes(), Some(vec![]));
    assert_eq!(StackValue::Array(vec![]).to_byte_string_bytes(), None);
}

#[test]
fn conversion_values_follow_neovm_primitive_rules() {
    assert_eq!(
        StackValue::Integer(128).convert_to_byte_string_value(),
        Some(StackValue::ByteString(vec![0x80, 0x00]))
    );
    assert_eq!(
        StackValue::Boolean(false).convert_to_buffer_value(),
        Some(StackValue::Buffer(vec![0]))
    );
    assert_eq!(
        StackValue::BigInteger(vec![0xff, 0x00]).convert_to_buffer_value(),
        Some(StackValue::Buffer(vec![0xff, 0x00]))
    );
    assert_eq!(
        StackValue::Null.convert_to_byte_string_value(),
        Some(StackValue::Null)
    );
    assert_eq!(
        StackValue::Null.convert_to_buffer_value(),
        Some(StackValue::Null)
    );
    assert_eq!(StackValue::Array(vec![]).convert_to_buffer_value(), None);
}

#[test]
fn neovm_type_tags_normalize_to_compact_runtime_tags() {
    assert_eq!(
        super::normalize_stack_item_type_tag(0x20),
        super::COMPACT_TAG_BOOLEAN
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x21),
        super::COMPACT_TAG_INTEGER
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x28),
        super::COMPACT_TAG_BYTESTRING
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x30),
        super::COMPACT_TAG_BUFFER
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x40),
        super::COMPACT_TAG_ARRAY
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x41),
        super::COMPACT_TAG_STRUCT
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(0x48),
        super::COMPACT_TAG_MAP
    );
    assert_eq!(
        super::normalize_stack_item_type_tag(super::COMPACT_TAG_POINTER),
        super::COMPACT_TAG_POINTER
    );
}

#[test]
fn stack_item_type_names_match_neo_vm() {
    assert_eq!(super::StackItemType::Any.name(), "Any");
    assert_eq!(super::StackItemType::Pointer.name(), "Pointer");
    assert_eq!(super::StackItemType::Boolean.name(), "Boolean");
    assert_eq!(super::StackItemType::Integer.name(), "Integer");
    assert_eq!(super::StackItemType::ByteString.name(), "ByteString");
    assert_eq!(super::StackItemType::Buffer.name(), "Buffer");
    assert_eq!(super::StackItemType::Array.name(), "Array");
    assert_eq!(super::StackItemType::Struct.name(), "Struct");
    assert_eq!(super::StackItemType::Map.name(), "Map");
    assert_eq!(
        super::StackItemType::InteropInterface.name(),
        "InteropInterface"
    );
}

#[test]
fn default_values_follow_shared_type_tag_rules() {
    assert_eq!(
        super::default_value_for_type_tag(0x20),
        StackValue::Boolean(false)
    );
    assert_eq!(
        super::default_value_for_type_tag(0x21),
        StackValue::Integer(0)
    );
    assert_eq!(
        super::default_value_for_type_tag(super::COMPACT_TAG_BIG_INTEGER),
        StackValue::Integer(0)
    );
    assert_eq!(
        super::default_value_for_type_tag(0x28),
        StackValue::ByteString(Vec::new())
    );
    assert_eq!(
        super::default_value_for_type_tag(0x30),
        StackValue::Buffer(Vec::new())
    );
    assert_eq!(
        super::default_value_for_type_tag(0x40),
        StackValue::Array(Vec::new())
    );
    assert_eq!(
        super::default_value_for_type_tag(0x41),
        StackValue::Struct(Vec::new())
    );
    assert_eq!(
        super::default_value_for_type_tag(0x48),
        StackValue::Map(Vec::new())
    );
    assert_eq!(
        super::default_value_for_type_tag(super::COMPACT_TAG_NULL),
        StackValue::Null
    );
    assert_eq!(super::default_value_for_type_tag(0xff), StackValue::Null);
}

#[test]
fn new_array_default_values_follow_neovm_rules() {
    assert_eq!(
        super::new_array_default_value_for_type_tag(0x21),
        StackValue::Integer(0)
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(super::COMPACT_TAG_INTEGER),
        StackValue::Integer(0)
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(0x28),
        StackValue::ByteString(Vec::new())
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(super::COMPACT_TAG_BYTESTRING),
        StackValue::ByteString(Vec::new())
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(0x20),
        StackValue::Boolean(false)
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(super::COMPACT_TAG_BOOLEAN),
        StackValue::Boolean(false)
    );
    assert_eq!(
        super::new_array_default_value_for_type_tag(0xff),
        StackValue::Null
    );
    assert_eq!(
        super::new_array_default_value_for_neovm_type_tag(super::NEOVM_STACK_ITEM_TYPE_ANY),
        StackValue::Null
    );
    assert_eq!(
        super::new_array_default_value_for_neovm_type_tag(super::NEOVM_STACK_ITEM_TYPE_BOOLEAN),
        StackValue::Boolean(false)
    );
    assert_eq!(
        super::new_array_default_value_for_neovm_type_tag(super::NEOVM_STACK_ITEM_TYPE_INTEGER),
        StackValue::Integer(0)
    );
    assert_eq!(
        super::new_array_default_value_for_neovm_type_tag(super::NEOVM_STACK_ITEM_TYPE_BYTESTRING),
        StackValue::ByteString(Vec::new())
    );
}

#[test]
fn byte_arg_pop_accepts_only_bytestring_and_buffer() {
    let mut byte_string_stack = vec![
        StackValue::Integer(7),
        StackValue::ByteString(b"neo".to_vec()),
    ];
    assert_eq!(
        super::pop_byte_arg(&mut byte_string_stack, "System.Crypto.SHA256"),
        Ok(b"neo".to_vec())
    );
    assert_eq!(byte_string_stack, vec![StackValue::Integer(7)]);

    let mut buffer_stack = vec![StackValue::Buffer(b"n4".to_vec())];
    assert_eq!(
        super::pop_byte_arg(&mut buffer_stack, "System.Crypto.SHA256"),
        Ok(b"n4".to_vec())
    );

    let mut integer_stack = vec![StackValue::Integer(1)];
    let error = super::pop_byte_arg(&mut integer_stack, "System.Crypto.SHA256")
        .expect_err("integer is not a byte syscall argument");
    assert!(error.contains("System.Crypto.SHA256 expects ByteString or Buffer"));

    let mut empty_stack = Vec::new();
    let error = super::pop_byte_arg(&mut empty_stack, "System.Crypto.SHA256")
        .expect_err("empty stack should report missing argument");
    assert_eq!(error, "System.Crypto.SHA256 expects one stack argument");
}

#[test]
fn byte_sequence_helpers_accept_only_bytestring_and_buffer() {
    let byte_string = StackValue::ByteString(b"neo".to_vec());
    let buffer = StackValue::Buffer(b"n4".to_vec());

    assert_eq!(super::byte_sequence_bytes(&byte_string), Some(&b"neo"[..]));
    assert_eq!(super::byte_sequence_bytes(&buffer), Some(&b"n4"[..]));
    assert_eq!(super::byte_sequence_len(&byte_string), Some(3));
    assert_eq!(super::byte_sequence_len(&buffer), Some(2));
    assert_eq!(
        super::byte_sequence_bytes(&StackValue::BigInteger(vec![1])),
        None
    );
    assert_eq!(super::byte_sequence_len(&StackValue::Integer(1)), None);
}

#[test]
fn stack_value_extractors_cover_native_contract_result_shapes() {
    assert_eq!(
        super::stack_value_as_i64(&StackValue::Integer(42)),
        Some(42)
    );
    assert_eq!(
        super::stack_value_as_i64(&StackValue::BigInteger(vec![0xff, 0x00])),
        Some(255)
    );
    assert_eq!(
        super::stack_value_as_i64(&StackValue::BigInteger(vec![0xff; 16])),
        Some(-1)
    );
    assert_eq!(
        super::stack_value_as_i64(&StackValue::BigInteger(vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
        ])),
        Some(i64::MIN)
    );
    assert_eq!(
        super::stack_value_as_i64(&StackValue::BigInteger(vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00,
        ])),
        None
    );
    assert_eq!(super::stack_value_as_i64(&StackValue::Null), None);

    assert_eq!(
        super::stack_value_as_bool(&StackValue::Boolean(true)),
        Some(true)
    );
    assert_eq!(
        super::stack_value_as_bool(&StackValue::Integer(0)),
        Some(false)
    );
    assert_eq!(super::stack_value_as_bool(&StackValue::Null), None);

    assert_eq!(
        super::stack_value_as_u32(&StackValue::Integer(4_294_967_295)),
        Some(u32::MAX)
    );
    assert_eq!(super::stack_value_as_u32(&StackValue::Integer(-1)), None);
    assert_eq!(
        super::stack_value_as_u8(&StackValue::Integer(255)),
        Some(255)
    );
    assert_eq!(super::stack_value_as_u8(&StackValue::Integer(256)), None);

    assert_eq!(
        super::stack_value_as_bytes(&StackValue::Buffer(vec![1, 2, 3])),
        Some(vec![1, 2, 3])
    );
    assert_eq!(
        super::stack_value_as_fixed_bytes::<4>(&StackValue::ByteString(vec![1, 2, 3, 4])),
        Some([1, 2, 3, 4])
    );
    assert_eq!(
        super::stack_value_as_fixed_bytes::<4>(&StackValue::ByteString(vec![1, 2, 3])),
        None
    );
    assert_eq!(
        super::stack_value_as_string(&StackValue::ByteString(b"neo".to_vec())).as_deref(),
        Some("neo")
    );
    assert_eq!(
        super::stack_value_as_string(&StackValue::ByteString(vec![0xff])),
        None
    );

    assert_eq!(
        super::stack_value_into_items(StackValue::Array(vec![StackValue::Integer(1)])),
        Some(vec![StackValue::Integer(1)])
    );
    assert_eq!(super::stack_value_into_items(StackValue::Integer(1)), None);
}

#[test]
fn concat_splice_values_uses_neovm_span_semantics() {
    assert_eq!(
        super::concat_splice_values(
            &StackValue::ByteString(b"neo".to_vec()),
            &StackValue::Buffer(b"n4".to_vec())
        ),
        Some(StackValue::Buffer(b"neon4".to_vec()))
    );
    assert_eq!(
        super::concat_splice_values(&StackValue::Integer(128), &StackValue::Boolean(true)),
        Some(StackValue::Buffer(vec![0x80, 0x00, 0x01]))
    );
    assert_eq!(
        super::concat_splice_values(&StackValue::Null, &StackValue::Buffer(vec![2])),
        None
    );
}

#[test]
fn slice_splice_value_uses_neovm_span_semantics() {
    assert_eq!(
        super::slice_splice_value(&StackValue::ByteString(b"hello".to_vec()), 1, 3),
        Some(StackValue::Buffer(b"ell".to_vec()))
    );
    assert_eq!(
        super::slice_splice_value(&StackValue::Integer(128), 0, 2),
        Some(StackValue::Buffer(vec![0x80, 0x00]))
    );
    assert_eq!(
        super::slice_splice_value(&StackValue::Buffer(b"hello".to_vec()), 5, 0),
        Some(StackValue::Buffer(Vec::new()))
    );
    assert_eq!(
        super::slice_splice_value(&StackValue::Buffer(b"hello".to_vec()), 4, 2),
        None
    );
    assert_eq!(super::slice_splice_value(&StackValue::Null, 0, 1), None);
}
