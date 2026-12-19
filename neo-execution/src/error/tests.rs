use super::*;

#[test]
fn test_error_creation() {
    let error = CoreError::invalid_format("test message");
    assert!(matches!(error, CoreError::Invalid { .. }));
    assert_eq!(error.to_string(), "Invalid: test message");
}

#[test]
fn test_error_categories() {
    assert_eq!(CoreError::invalid_format("test").category(), "validation");
    assert_eq!(CoreError::io("test").category(), "io");
    assert_eq!(CoreError::cryptographic("test").category(), "cryptography");
}

#[test]
fn test_retryable_errors() {
    assert!(CoreError::network("test").is_retryable());
    assert!(CoreError::timeout(1000).is_retryable());
    assert!(!CoreError::invalid_format("test").is_retryable());
}

#[test]
fn test_user_vs_system_errors() {
    assert!(CoreError::invalid_data("test").is_user_error());
    assert!(!CoreError::invalid_data("test").is_system_error());

    assert!(CoreError::network("test").is_system_error());
    assert!(!CoreError::network("test").is_user_error());
}

#[test]
fn test_insufficient_gas_error() {
    let error = CoreError::insufficient_gas(1000, 500);
    assert_eq!(
        error.to_string(),
        "Insufficient gas: required 1000, available 500"
    );
}

#[test]
fn test_buffer_overflow_error() {
    let error = CoreError::buffer_overflow(100, 50);
    assert_eq!(
        error.to_string(),
        "Buffer overflow: attempted to read 100 bytes, but only 50 available"
    );
}

#[test]
fn test_from_std_errors() {
    let io_error = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
    let core_error = CoreError::from(io_error);
    assert!(matches!(core_error, CoreError::Io { .. }));

    let parse_error = "abc".parse::<i32>().unwrap_err();
    let core_error = CoreError::from(parse_error);
    assert!(matches!(core_error, CoreError::TypeConversion { .. }));
}

#[test]
fn all_variants_preserve_display_category_and_classification() {
    let cases = [
        (
            CoreError::invalid_format("x"),
            "Invalid: x",
            "validation",
            false,
            true,
        ),
        (CoreError::io("x"), "I/O error: x", "io", true, false),
        (
            CoreError::serialization("x"),
            "Codec error: x",
            "serialization",
            false,
            false,
        ),
        (
            CoreError::invalid_operation("x"),
            "Invalid operation: x",
            "operation",
            false,
            true,
        ),
        (
            CoreError::system("x"),
            "System error: x",
            "system",
            true,
            false,
        ),
        (
            CoreError::insufficient_gas(9, 2),
            "Insufficient gas: required 9, available 2",
            "resource",
            false,
            true,
        ),
        (
            CoreError::cryptographic("x"),
            "Cryptographic error: x",
            "cryptography",
            false,
            true,
        ),
        (
            CoreError::Base58Decode {
                message: "x".into(),
            },
            "Base58 decoding error: x",
            "serialization",
            false,
            true,
        ),
        (
            CoreError::buffer_overflow(9, 2),
            "Buffer overflow: attempted to read 9 bytes, but only 2 available",
            "buffer",
            false,
            false,
        ),
        (
            CoreError::EndOfStream,
            "Unexpected end of stream",
            "buffer",
            false,
            false,
        ),
        (
            CoreError::configuration("x"),
            "Configuration error: x",
            "configuration",
            false,
            false,
        ),
        (
            CoreError::network("x"),
            "Network error: x",
            "io",
            true,
            false,
        ),
        (
            CoreError::timeout(9),
            "Operation timed out after 9ms",
            "timeout",
            true,
            false,
        ),
        (
            CoreError::not_found("x"),
            "Resource not found: x",
            "resource",
            false,
            false,
        ),
        (
            CoreError::already_exists("x"),
            "Resource already exists: x",
            "resource",
            false,
            false,
        ),
        (
            CoreError::validation_failed("x"),
            "Validation failed: x",
            "validation",
            false,
            true,
        ),
        (
            CoreError::type_conversion("a", "b"),
            "Type conversion failed: cannot convert a to b",
            "conversion",
            false,
            true,
        ),
        (
            CoreError::native_contract("x"),
            "Execution error: x",
            "execution",
            false,
            false,
        ),
        (
            CoreError::compression("x"),
            "Compression error: x",
            "compression",
            false,
            false,
        ),
    ];
    for (error, display, category, retryable, user_error) in cases {
        assert_eq!(error.to_string(), display);
        assert_eq!(error.category(), category);
        assert_eq!(error.is_retryable(), retryable);
        assert_eq!(error.is_user_error(), user_error);
        assert_eq!(error.is_system_error(), !user_error);
        assert_eq!(error.clone(), error);
    }
}

#[test]
fn constructor_aliases_preserve_variants_and_fields() {
    assert_eq!(CoreError::invalid_data("x"), CoreError::invalid_format("x"));
    assert_eq!(
        CoreError::invalid_argument("x"),
        CoreError::invalid_format("x")
    );
}

#[test]
fn primitive_conversions_preserve_structured_fields() {
    let cases = [
        (
            PrimitiveError::invalid_format("format"),
            CoreError::invalid_format("format"),
        ),
        (
            PrimitiveError::invalid_data("data"),
            CoreError::invalid_data("data"),
        ),
        (
            PrimitiveError::buffer_overflow(23, 7),
            CoreError::BufferOverflow {
                requested: 23,
                available: 7,
            },
        ),
        (
            PrimitiveError::type_conversion("source", "target"),
            CoreError::TypeConversion {
                from: "source".into(),
                to: "target".into(),
            },
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(CoreError::from(source), expected);
    }
}

#[test]
fn io_conversion_preserves_codec_prefix() {
    let sources = [
        neo_primitives::codec::IoError::Format,
        neo_primitives::codec::IoError::InvalidUtf8,
        neo_primitives::codec::IoError::InvalidData {
            context: "script".into(),
            value: "oversized".into(),
        },
        neo_primitives::codec::IoError::Io(std::io::Error::other("write failed")),
    ];
    for source in sources {
        let message = source.to_string();
        let error = CoreError::from(source);
        assert_eq!(error.to_string(), format!("Codec error: {message}"));
        assert_eq!(error, CoreError::Codec { message });
        assert_eq!(error.category(), "serialization");
        assert!(!error.is_retryable());
    }
}

#[test]
fn vm_and_storage_conversions_preserve_invalid_operation_text() {
    let vm_error = neo_vm::VmError::invalid_operation_msg("vm failure");
    let vm_message = vm_error.to_string();
    assert_eq!(
        CoreError::from(vm_error),
        CoreError::InvalidOperation {
            message: vm_message
        }
    );

    for source in [
        neo_storage::StorageError::ReadOnly,
        neo_storage::StorageError::key_not_found("key"),
        neo_storage::StorageError::serialization("bytes"),
        neo_storage::StorageError::backend("backend"),
        neo_storage::StorageError::invalid_operation("operation"),
        neo_storage::StorageError::commit_failed("commit"),
        neo_storage::StorageError::io("io"),
    ] {
        let message = source.to_string();
        assert_eq!(
            CoreError::from(source),
            CoreError::InvalidOperation { message }
        );
    }
}

#[test]
fn remaining_std_conversions_preserve_messages() {
    assert_eq!(
        CoreError::from(std::fmt::Error),
        CoreError::serialization(std::fmt::Error.to_string())
    );
    assert_eq!(
        CoreError::from("abc".parse::<f64>().unwrap_err()),
        CoreError::type_conversion("string", "float")
    );
    let bytes = vec![0xff];
    assert_eq!(
        CoreError::from(String::from_utf8(bytes.clone()).unwrap_err()),
        CoreError::invalid_data("invalid UTF-8 sequence")
    );
    assert_eq!(
        CoreError::from(std::str::from_utf8(&bytes).unwrap_err()),
        CoreError::invalid_data("invalid UTF-8 sequence")
    );
}

#[test]
fn native_error_adapter_and_result_aliases_preserve_execution_variant() {
    let result: Result<(), &str> = Err("native failure");
    let mapped: CoreResult<()> = result.native_err();
    assert_eq!(mapped, Err(CoreError::native_contract("native failure")));
    let result: Result<u8> = Ok(7);
    assert_eq!(result.native_err(), Ok(7));
}

#[test]
fn unknown_hardfork_matches_csharp_exception_message() {
    let error = CoreError::unknown_hardfork("HF_Basilisk");
    assert_eq!(
        error.to_string(),
        "Unknown hardfork: HF_Basilisk. Update node software to the latest version to continue."
    );
    assert!(error.is_unknown_hardfork());
    assert_eq!(error.category(), "operation");
}
