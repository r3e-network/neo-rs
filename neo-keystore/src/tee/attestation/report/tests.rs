use super::*;

#[test]
fn test_simulated_report() {
    let report_data = [0x42u8; 64];
    let report = AttestationReport::simulated(report_data);

    assert_eq!(report.report_type, ReportType::Simulated);
    assert_eq!(report.report_data, report_data);
    assert!(report.verify());
}

#[test]
fn test_report_serialization() {
    let report = AttestationReport::simulated([0u8; 64]);
    let bytes = report.to_bytes();
    let restored = AttestationReport::from_bytes(&bytes).unwrap();

    assert_eq!(restored.mrenclave, report.mrenclave);
    assert_eq!(restored.mrsigner, report.mrsigner);
}

#[test]
fn test_timestamp_verification() {
    let report = AttestationReport::simulated([0u8; 64]);

    // Should be valid within 24 hours
    assert!(report.verify_timestamp(Duration::from_secs(MAX_REPORT_AGE_SECONDS)));

    // Should be valid within 1 second (assuming test runs fast)
    assert!(report.verify_timestamp(Duration::from_secs(1)));

    // A report generated in the past must be rejected by a zero max-age.
    // Using `simulated()`'s `now()` timestamp here was a race: on a fast
    // machine the age can be exactly 0 and satisfy `age <= max_age`.
    let mut expired = AttestationReport::simulated([0u8; 64]);
    expired.timestamp = SystemTime::now() - Duration::from_secs(2);
    assert!(!expired.verify_timestamp(Duration::from_secs(0)));
}

#[test]
fn test_security_version_verification() {
    let mut report = AttestationReport::simulated([0u8; 64]);
    report.isv_svn = 5;

    assert!(report.verify_security_version(1));
    assert!(report.verify_security_version(5));
    assert!(!report.verify_security_version(6));
}

#[test]
fn test_mrenclave_verification() {
    let expected = [0x42u8; 32];
    let report = AttestationReport::simulated_with_measurements([0u8; 64], expected, [0u8; 32]);

    assert!(report.verify_mrenclave(&expected));
    assert!(!report.verify_mrenclave(&[0x00u8; 32]));
}

#[test]
fn test_mrsigner_verification() {
    let expected = [0x42u8; 32];
    let report = AttestationReport::simulated_with_measurements([0u8; 64], [0u8; 32], expected);

    assert!(report.verify_mrsigner(&expected));
    assert!(!report.verify_mrsigner(&[0x00u8; 32]));
}

#[test]
fn test_full_validation() {
    let mrenclave = [0x42u8; 32];
    let mrsigner = [0x43u8; 32];

    let report = AttestationReport::simulated_with_measurements([0u8; 64], mrenclave, mrsigner);

    let options = QuoteValidationOptions {
        expected_mrenclave: Some(mrenclave),
        expected_mrsigner: Some(mrsigner),
        min_isv_svn: 1,
        max_age: Duration::from_secs(MAX_REPORT_AGE_SECONDS),
        require_non_debug: false,
    };

    assert_eq!(report.validate(&options), QuoteValidationResult::Valid);

    // Wrong MRENCLAVE
    let wrong_options = QuoteValidationOptions {
        expected_mrenclave: Some([0x00u8; 32]),
        expected_mrsigner: Some(mrsigner),
        min_isv_svn: 1,
        max_age: Duration::from_secs(MAX_REPORT_AGE_SECONDS),
        require_non_debug: false,
    };
    assert_eq!(
        report.validate(&wrong_options),
        QuoteValidationResult::InvalidMrEnclave
    );
}

#[test]
fn test_quote_validation_result() {
    assert!(QuoteValidationResult::Valid.is_valid());
    assert!(!QuoteValidationResult::Expired.is_valid());
    assert!(!QuoteValidationResult::InvalidMrEnclave.is_valid());

    assert_eq!(QuoteValidationResult::Valid.description(), "Quote is valid");
    assert_eq!(
        QuoteValidationResult::Expired.description(),
        "Quote has expired"
    );
}

#[test]
fn test_quote_parse_too_short() {
    let short_bytes = vec![0u8; 100];
    assert!(Quote::from_bytes(&short_bytes).is_none());
}

#[test]
fn test_quote_parse_minimal() {
    // Create a minimal valid SGX quote v3 structure (436-byte fixed prefix).
    let mut bytes = vec![0u8; 436];

    // Set version to 3 (ECDSA)
    bytes[0] = 3;
    bytes[1] = 0;

    // Set signature type to ECDSA
    bytes[2] = 2;
    bytes[3] = 0;

    // Set ISV SVN to valid value (at offset 48 + 258)
    bytes[48 + 258] = 1;
    bytes[48 + 259] = 0;

    let quote = Quote::from_bytes(&bytes).unwrap();
    assert_eq!(quote.version, 3);
    assert_eq!(quote.signature_type, 2);
    assert_eq!(quote.isv_svn, 1);
}

#[test]
fn test_quote_parse_uses_sgx_v3_report_body_offsets() {
    let mut bytes = vec![0u8; 436];
    bytes[0] = 3;
    bytes[2] = 2;

    let mrenclave = [0x11u8; 32];
    let mrsigner = [0x22u8; 32];
    let report_data = [0x33u8; 64];

    bytes[48 + 64..48 + 96].copy_from_slice(&mrenclave);
    bytes[48 + 128..48 + 160].copy_from_slice(&mrsigner);
    bytes[48 + 320..48 + 384].copy_from_slice(&report_data);

    bytes[48 + 48] = 0x02; // debug bit
    bytes[48 + 256] = 0x34;
    bytes[48 + 257] = 0x12; // isv_prod_id = 0x1234
    bytes[48 + 258] = 0x78;
    bytes[48 + 259] = 0x56; // isv_svn = 0x5678

    let quote = Quote::from_bytes(&bytes).expect("quote should parse");
    assert_eq!(quote.mrenclave, mrenclave);
    assert_eq!(quote.mrsigner, mrsigner);
    assert_eq!(quote.report_data, report_data);
    assert_eq!(quote.attributes[0] & 0x02, 0x02);
    assert_eq!(quote.isv_prod_id, 0x1234);
    assert_eq!(quote.isv_svn, 0x5678);
}

/// Build a minimal 436-byte SGX quote v3 prefix carrying the given fields.
fn build_quote(
    mrenclave: [u8; 32],
    mrsigner: [u8; 32],
    report_data: [u8; 64],
    isv_prod_id: u16,
    isv_svn: u16,
    debug: bool,
) -> Vec<u8> {
    let mut bytes = vec![0u8; 436];
    bytes[0] = 3; // version 3 (ECDSA)
    bytes[2] = 2; // ECDSA signature type
    bytes[48 + 64..48 + 96].copy_from_slice(&mrenclave);
    bytes[48 + 128..48 + 160].copy_from_slice(&mrsigner);
    bytes[48 + 320..48 + 384].copy_from_slice(&report_data);
    if debug {
        bytes[48 + 48] = 0x02;
    }
    bytes[48 + 256..48 + 258].copy_from_slice(&isv_prod_id.to_le_bytes());
    bytes[48 + 258..48 + 260].copy_from_slice(&isv_svn.to_le_bytes());
    bytes
}

fn quote_backed_report(
    mrenclave: [u8; 32],
    mrsigner: [u8; 32],
    report_data: [u8; 64],
) -> AttestationReport {
    let mut report =
        AttestationReport::simulated_with_measurements(report_data, mrenclave, mrsigner);
    report.report_type = ReportType::Remote;
    report.quote = Some(build_quote(mrenclave, mrsigner, report_data, 1, 1, false));
    report
}

#[test]
fn test_quote_binding_accepts_matching_fields() {
    let mrenclave = [0x11u8; 32];
    let mrsigner = [0x22u8; 32];
    let report_data = [0x33u8; 64];

    let report = quote_backed_report(mrenclave, mrsigner, report_data);
    assert_eq!(report.verify_quote_binding(), QuoteValidationResult::Valid);
}

#[test]
fn test_quote_binding_rejects_tampered_measurements() {
    let mrenclave = [0x11u8; 32];
    let mrsigner = [0x22u8; 32];
    let report_data = [0x33u8; 64];

    let mut report = quote_backed_report(mrenclave, mrsigner, report_data);
    report.mrenclave = [0x99u8; 32];
    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::ReportQuoteMismatch
    );

    let mut report = quote_backed_report(mrenclave, mrsigner, report_data);
    report.mrsigner = [0x99u8; 32];
    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::ReportQuoteMismatch
    );
}

#[test]
fn test_quote_binding_rejects_tampered_version_and_report_data() {
    let mrenclave = [0x11u8; 32];
    let mrsigner = [0x22u8; 32];
    let report_data = [0x33u8; 64];

    let mut report = quote_backed_report(mrenclave, mrsigner, report_data);
    report.isv_svn = 9;
    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::ReportQuoteMismatch
    );

    let mut report = quote_backed_report(mrenclave, mrsigner, report_data);
    report.report_data = [0x44u8; 64];
    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::ReportQuoteMismatch
    );

    let mut report = quote_backed_report(mrenclave, mrsigner, report_data);
    report.attributes.debug = true;
    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::ReportQuoteMismatch
    );
}

#[test]
fn test_quote_binding_requires_a_quote() {
    let mut report = AttestationReport::simulated([0u8; 64]);
    report.report_type = ReportType::Remote;

    assert_eq!(
        report.verify_quote_binding(),
        QuoteValidationResult::InvalidFormat
    );
}

#[test]
fn test_quote_parse_validates_version_tee_type_and_signature_len() {
    let mut v4_sgx = vec![0u8; 440];
    v4_sgx[0..2].copy_from_slice(&4u16.to_le_bytes());
    v4_sgx[2..4].copy_from_slice(&2u16.to_le_bytes());
    v4_sgx[4..8].copy_from_slice(&0u32.to_le_bytes()); // TEE_TYPE_SGX
    v4_sgx[432..436].copy_from_slice(&4u32.to_le_bytes());
    assert!(Quote::from_bytes(&v4_sgx).is_some());

    // TDX v4 quote (tee_type = 0x81) must be rejected fail-closed.
    let mut v4_tdx = v4_sgx.clone();
    v4_tdx[4..8].copy_from_slice(&0x81u32.to_le_bytes());
    assert!(Quote::from_bytes(&v4_tdx).is_none());

    // Unsupported version (e.g. 5) must be rejected.
    let mut v5 = v4_sgx.clone();
    v5[0..2].copy_from_slice(&5u16.to_le_bytes());
    assert!(Quote::from_bytes(&v5).is_none());

    // Mismatched signature_data_len must be rejected.
    let mut bad_len = v4_sgx;
    bad_len[432..436].copy_from_slice(&16u32.to_le_bytes());
    assert!(Quote::from_bytes(&bad_len).is_none());
}
