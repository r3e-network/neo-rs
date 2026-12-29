//! Pure-Rust offline cryptographic [`ChainVerifier`] implementations powered by
//! `ring` (zero C++ dynamic libraries, zero `libloading`, `#![forbid(unsafe_code)]`).
//!
//! Provides real vendor root-of-trust signature verification for:
//!
//! - [`IntelTdxDcapVerifier`]: verifies Intel DCAP Quote v4 (`TD10`) end-to-end:
//!   PEM PCK chain (`Root -> Intermediate -> PCK Leaf`, P-256) pinned to an
//!   explicit Intel SGX Root CA DER, `qe_report` P-256 signature by PCK Leaf,
//!   `SHA256(attestation_key || qe_auth_data)` binding inside `qe_report_data`,
//!   and the quote body ECDSA P-256 signature over `quote[0..632]`.
//! - [`AwsNitroChainVerifier`]: verifies the full AWS Nitro `cabundle` + leaf
//!   certificate chain against an operator-pinned AWS Nitro Root CA DER (P-384),
//!   reconstructs the RFC 8152 `COSE_Sign1` `Sig_structure`, and verifies the
//!   96-byte raw `r || s` ECDSA P-384 SHA-384 signature.
//! - [`AmdSevSnpChainVerifier`]: verifies real AMD SEV-SNP `ARK -> ASK -> VCEK`
//!   (Pub #57230: 4096-bit RSA-PSS SHA-384 `ARK` and `ASK` signing an ECDSA P-384
//!   `VCEK` leaf) against an operator-pinned AMD ARK Root DER, validates strict
//!   zero padding on AMD's little-endian `(r[72], s[72])` signature field, and
//!   verifies `report[0..672]` via ECDSA P-384 SHA-384.
//!
//! Every X.509 chain enforces RFC 5280 structural invariants: outer/inner
//! `signatureAlgorithm` equality, `Issuer == parent.Subject` name chaining,
//! validity window (`notBefore <= now <= notAfter`), v3 `BasicConstraints`
//! (`cA == TRUE` and strict `pathLenConstraint` for every CA, `cA == FALSE` for
//! the end-entity leaf), and `KeyUsage` (`keyCertSign` on every CA).

#![forbid(unsafe_code)]

use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_ASN1,
    ECDSA_P384_SHA384_FIXED, RSA_PSS_2048_8192_SHA384, UnparsedPublicKey, VerificationAlgorithm,
};

use super::amd_sev_snp::{SEV_SNP_REPORT_LEN, parse_sev_snp_report};
use super::aws_nitro::{extract_cose_sign1_parts, parse_nitro_cose_sign1};
use super::intel_tdx::parse_tdx_quote_v4;
use super::{ChainVerifier, TeeBackend};
use crate::tee::error::{TeeError, TeeResult};

const MAX_CERT_DER_BYTES: usize = 16 * 1024;
const MIN_AMD_RSA_MODULUS_BYTES: usize = 512; // 4096 bits (AMD Pub #57230)
const MAX_AMD_RSA_MODULUS_BYTES: usize = 1024; // 8192 bits (ring RSA_PSS_2048_8192_SHA384 bound)

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]; // 1.2.840.10045.2.1
const OID_SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22]; // 1.3.132.0.34
const OID_SECP256R1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]; // 1.2.840.10045.3.1.7
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]; // 1.2.840.10045.4.3.2
const OID_ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03]; // 1.2.840.10045.4.3.3
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01]; // 1.2.840.113549.1.1.1
const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a]; // 1.2.840.113549.1.1.10
const OID_MGF1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x08]; // 1.2.840.113549.1.1.8
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02]; // 2.16.840.1.101.3.4.2.2
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f]; // 2.5.29.15
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13]; // 2.5.29.19

const TDX_SIGNED_PREFIX_LEN: usize = 48 + 584;
const SGX_SIGNED_PREFIX_LEN: usize = 48 + 384;
const QE_REPORT_LEN: usize = 384;
const QE_REPORT_DATA_OFF: usize = 320;

#[derive(Clone, Copy)]
struct DerTlv<'a> {
    tag: u8,
    /// Full encoded TLV slice (tag + length + value), needed for verifying `tbsCertificate`.
    full: &'a [u8],
    /// Content bytes inside the TLV.
    value: &'a [u8],
}

fn read_der_tlv<'a>(data: &'a [u8], pos: &mut usize) -> TeeResult<DerTlv<'a>> {
    let start = *pos;
    let tag = *data
        .get(*pos)
        .ok_or_else(|| TeeError::AttestationFailed("truncated DER tag".to_string()))?;
    *pos += 1;
    let len_byte = *data
        .get(*pos)
        .ok_or_else(|| TeeError::AttestationFailed("truncated DER length".to_string()))?;
    *pos += 1;
    let len = if (len_byte & 0x80) == 0 {
        usize::from(len_byte)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 {
            return Err(TeeError::AttestationFailed(
                "unsupported DER definite length encoding".to_string(),
            ));
        }
        let end_len = pos
            .checked_add(count)
            .ok_or_else(|| TeeError::AttestationFailed("DER length overflow".to_string()))?;
        let slice = data
            .get(*pos..end_len)
            .ok_or_else(|| TeeError::AttestationFailed("truncated DER long length".to_string()))?;
        *pos = end_len;
        let mut acc = 0usize;
        for &b in slice {
            acc = (acc << 8) | usize::from(b);
        }
        acc
    };
    let end = pos
        .checked_add(len)
        .ok_or_else(|| TeeError::AttestationFailed("DER content overflow".to_string()))?;
    let value = data
        .get(*pos..end)
        .ok_or_else(|| TeeError::AttestationFailed("truncated DER value".to_string()))?;
    *pos = end;
    Ok(DerTlv {
        tag,
        full: &data[start..end],
        value,
    })
}

fn read_exact_sequence(data: &[u8]) -> TeeResult<Vec<DerTlv<'_>>> {
    let mut pos = 0usize;
    let outer = read_der_tlv(data, &mut pos)?;
    if pos != data.len() || outer.tag != 0x30 {
        return Err(TeeError::AttestationFailed(
            "expected a single DER SEQUENCE".to_string(),
        ));
    }
    let mut items = Vec::new();
    let mut inner = 0usize;
    while inner < outer.value.len() {
        items.push(read_der_tlv(outer.value, &mut inner)?);
    }
    Ok(items)
}

fn current_unix_secs() -> i64 {
    i64::try_from(neo_primitives::time_provider::unix_millis() / 1000).unwrap_or(0)
}

fn parse_der_nonneg_u64(value: &[u8]) -> TeeResult<u64> {
    if value.is_empty() || (value[0] & 0x80) != 0 {
        return Err(TeeError::AttestationFailed(
            "expected non-negative DER INTEGER".to_string(),
        ));
    }
    if value.len() > 1 && value[0] == 0x00 && (value[1] & 0x80) == 0 {
        return Err(TeeError::AttestationFailed(
            "non-canonical DER INTEGER leading zero".to_string(),
        ));
    }
    let trimmed = if value.len() > 1 && value[0] == 0x00 {
        &value[1..]
    } else {
        value
    };
    if trimmed.len() > 8 {
        return Err(TeeError::AttestationFailed(
            "DER INTEGER exceeds u64 range".to_string(),
        ));
    }
    let mut acc = 0u64;
    for &b in trimmed {
        acc = (acc << 8) | u64::from(b);
    }
    Ok(acc)
}

fn parse_ascii_digits(bytes: &[u8]) -> TeeResult<i64> {
    let mut acc = 0i64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return Err(TeeError::AttestationFailed(
                "invalid digit in X.509 time".to_string(),
            ));
        }
        acc = acc * 10 + i64::from(b - b'0');
    }
    Ok(acc)
}

/// Converts a proleptic Gregorian calendar date `(year, month 1..=12, day 1..=31)`
/// to days since 1970-01-01 (Howard Hinnant's civil-to-days algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> TeeResult<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(TeeError::AttestationFailed(
            "X.509 validity date out of range".to_string(),
        ));
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        2 if is_leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > max_day {
        return Err(TeeError::AttestationFailed(
            "X.509 validity day exceeds month length".to_string(),
        ));
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok(era * 146_097 + doe - 719_468)
}

fn parse_x509_time_unix_secs(tlv: DerTlv<'_>) -> TeeResult<i64> {
    let bytes = tlv.value;
    let (year, rest) = match tlv.tag {
        0x17 => {
            // UTCTime: YYMMDDHHMMSSZ (RFC 5280 §4.1.2.5.1)
            if bytes.len() != 13 || bytes[12] != b'Z' {
                return Err(TeeError::AttestationFailed(
                    "invalid X.509 UTCTime encoding".to_string(),
                ));
            }
            let yy = parse_ascii_digits(&bytes[0..2])?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, &bytes[2..12])
        }
        0x18 => {
            // GeneralizedTime: YYYYMMDDHHMMSSZ (RFC 5280 §4.1.2.5.2)
            if bytes.len() != 15 || bytes[14] != b'Z' {
                return Err(TeeError::AttestationFailed(
                    "invalid X.509 GeneralizedTime encoding".to_string(),
                ));
            }
            let year = parse_ascii_digits(&bytes[0..4])?;
            (year, &bytes[4..14])
        }
        _ => {
            return Err(TeeError::AttestationFailed(
                "unsupported X.509 validity time tag".to_string(),
            ));
        }
    };
    let month = parse_ascii_digits(&rest[0..2])?;
    let day = parse_ascii_digits(&rest[2..4])?;
    let hour = parse_ascii_digits(&rest[4..6])?;
    let min = parse_ascii_digits(&rest[6..8])?;
    let sec = parse_ascii_digits(&rest[8..10])?;
    if hour > 23 || min > 59 || sec > 59 {
        return Err(TeeError::AttestationFailed(
            "X.509 validity clock time out of range".to_string(),
        ));
    }
    let days = days_from_civil(year, month, day)?;
    Ok(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

#[derive(Clone, Copy, Default)]
struct ParsedBasicConstraints {
    is_ca: bool,
    path_len: Option<u64>,
}

struct ParsedX509Cert<'a> {
    version: u64,
    tbs_der: &'a [u8],
    sig_alg_der: &'a [u8],
    sig_alg_oid: &'a [u8],
    sig_alg_params: Option<DerTlv<'a>>,
    issuer_der: &'a [u8],
    subject_der: &'a [u8],
    not_before: i64,
    not_after: i64,
    spki_der: &'a [u8],
    sig_bytes: &'a [u8],
    basic_constraints: Option<ParsedBasicConstraints>,
    key_cert_sign: Option<bool>,
}

fn parse_basic_constraints(ext_value: &[u8]) -> TeeResult<ParsedBasicConstraints> {
    let fields = read_exact_sequence(ext_value)?;
    let mut out = ParsedBasicConstraints::default();
    let mut idx = 0usize;
    if let Some(first) = fields.get(idx)
        && first.tag == 0x01
    {
        if first.value.len() != 1 {
            return Err(TeeError::AttestationFailed(
                "invalid DER BOOLEAN in BasicConstraints".to_string(),
            ));
        }
        out.is_ca = match first.value[0] {
            0x00 => false,
            0xFF => true,
            _ => {
                return Err(TeeError::AttestationFailed(
                    "non-canonical DER BOOLEAN in BasicConstraints".to_string(),
                ));
            }
        };
        idx += 1;
    }
    if let Some(second) = fields.get(idx) {
        if second.tag != 0x02 {
            return Err(TeeError::AttestationFailed(
                "invalid pathLenConstraint tag in BasicConstraints".to_string(),
            ));
        }
        out.path_len = Some(parse_der_nonneg_u64(second.value)?);
        idx += 1;
    }
    if idx != fields.len() {
        return Err(TeeError::AttestationFailed(
            "unexpected trailing fields in BasicConstraints".to_string(),
        ));
    }
    Ok(out)
}

fn parse_key_usage_cert_sign(ext_value: &[u8]) -> TeeResult<bool> {
    let mut pos = 0usize;
    let bits = read_der_tlv(ext_value, &mut pos)?;
    if pos != ext_value.len() || bits.tag != 0x03 || bits.value.is_empty() {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 KeyUsage BIT STRING".to_string(),
        ));
    }
    let unused = bits.value[0];
    if unused > 7 {
        return Err(TeeError::AttestationFailed(
            "invalid unused bits count in KeyUsage".to_string(),
        ));
    }
    let payload = &bits.value[1..];
    // keyCertSign is bit 5 (MSB-first => byte 0, mask 0x04).
    let set = payload.first().is_some_and(|b| (b & 0x04) != 0);
    // Reject if bit 5 falls inside the unused trailing bits.
    if payload.len() == 1 && unused > 2 && set {
        return Err(TeeError::AttestationFailed(
            "KeyUsage keyCertSign bit falls within unused bits".to_string(),
        ));
    }
    Ok(set)
}

fn parse_x509_cert(der: &[u8]) -> TeeResult<ParsedX509Cert<'_>> {
    if der.is_empty() || der.len() > MAX_CERT_DER_BYTES {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 DER certificate size".to_string(),
        ));
    }
    let cert_fields = read_exact_sequence(der)?;
    if cert_fields.len() != 3 {
        return Err(TeeError::AttestationFailed(
            "X.509 Certificate must contain 3 fields".to_string(),
        ));
    }
    let tbs = cert_fields[0];
    let outer_sig_alg = cert_fields[1];
    let sig_bitstring = cert_fields[2];
    if tbs.tag != 0x30 || outer_sig_alg.tag != 0x30 {
        return Err(TeeError::AttestationFailed(
            "X.509 tbsCertificate and signatureAlgorithm must be SEQUENCEs".to_string(),
        ));
    }
    if sig_bitstring.tag != 0x03 || sig_bitstring.value.first().copied() != Some(0x00) {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 signatureValue BIT STRING".to_string(),
        ));
    }
    let sig_bytes = &sig_bitstring.value[1..];

    let outer_alg_fields = read_exact_sequence(outer_sig_alg.full)?;
    if outer_alg_fields.is_empty() || outer_alg_fields.len() > 2 || outer_alg_fields[0].tag != 0x06
    {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 outer signatureAlgorithm".to_string(),
        ));
    }
    let sig_alg_oid = outer_alg_fields[0].value;
    let sig_alg_params = outer_alg_fields.get(1).copied();

    // Parse full TBSCertificate layout per RFC 5280 §4.1.
    let mut p = 0usize;
    let mut first = read_der_tlv(tbs.value, &mut p)?;
    let version = if first.tag == 0xa0 {
        let mut vp = 0usize;
        let v_int = read_der_tlv(first.value, &mut vp)?;
        if vp != first.value.len() || v_int.tag != 0x02 {
            return Err(TeeError::AttestationFailed(
                "invalid X.509 version field".to_string(),
            ));
        }
        let ver = parse_der_nonneg_u64(v_int.value)?;
        if ver > 2 {
            return Err(TeeError::AttestationFailed(
                "unsupported X.509 certificate version".to_string(),
            ));
        }
        first = read_der_tlv(tbs.value, &mut p)?;
        ver
    } else {
        0 // v1
    };
    if first.tag != 0x02 {
        return Err(TeeError::AttestationFailed(
            "X.509 serialNumber must be INTEGER".to_string(),
        ));
    }
    let inner_sig_alg = read_der_tlv(tbs.value, &mut p)?;
    if inner_sig_alg.tag != 0x30 || inner_sig_alg.full != outer_sig_alg.full {
        return Err(TeeError::AttestationFailed(
            "X.509 outer signatureAlgorithm does not match tbsCertificate.signature".to_string(),
        ));
    }
    let issuer = read_der_tlv(tbs.value, &mut p)?;
    if issuer.tag != 0x30 {
        return Err(TeeError::AttestationFailed(
            "X.509 issuer must be a SEQUENCE".to_string(),
        ));
    }
    let validity = read_der_tlv(tbs.value, &mut p)?;
    let validity_fields = read_exact_sequence(validity.full)?;
    if validity_fields.len() != 2 {
        return Err(TeeError::AttestationFailed(
            "X.509 validity must contain notBefore and notAfter".to_string(),
        ));
    }
    let not_before = parse_x509_time_unix_secs(validity_fields[0])?;
    let not_after = parse_x509_time_unix_secs(validity_fields[1])?;
    if not_before > not_after {
        return Err(TeeError::AttestationFailed(
            "X.509 validity notBefore exceeds notAfter".to_string(),
        ));
    }
    let subject = read_der_tlv(tbs.value, &mut p)?;
    if subject.tag != 0x30 {
        return Err(TeeError::AttestationFailed(
            "X.509 subject must be a SEQUENCE".to_string(),
        ));
    }
    let spki = read_der_tlv(tbs.value, &mut p)?;
    if spki.tag != 0x30 {
        return Err(TeeError::AttestationFailed(
            "X.509 SubjectPublicKeyInfo must be a SEQUENCE".to_string(),
        ));
    }

    let mut basic_constraints = None;
    let mut key_cert_sign = None;
    while p < tbs.value.len() {
        let opt = read_der_tlv(tbs.value, &mut p)?;
        match opt.tag {
            0x81 | 0x82 if version >= 1 => {} // issuerUniqueID / subjectUniqueID
            0xa3 if version == 2 => {
                let exts = read_exact_sequence(opt.value)?;
                for ext_tlv in exts {
                    let ext_fields = read_exact_sequence(ext_tlv.full)?;
                    if ext_fields.len() != 2 && ext_fields.len() != 3 {
                        return Err(TeeError::AttestationFailed(
                            "malformed X.509 extension".to_string(),
                        ));
                    }
                    if ext_fields[0].tag != 0x06 {
                        return Err(TeeError::AttestationFailed(
                            "X.509 extension OID must be tag 0x06".to_string(),
                        ));
                    }
                    let (oid, value_tlv) = if ext_fields.len() == 3 {
                        if ext_fields[1].tag != 0x01 || ext_fields[1].value.len() != 1 {
                            return Err(TeeError::AttestationFailed(
                                "malformed X.509 extension critical flag".to_string(),
                            ));
                        }
                        if ext_fields[1].value[0] != 0x00 && ext_fields[1].value[0] != 0xFF {
                            return Err(TeeError::AttestationFailed(
                                "non-canonical X.509 extension critical flag".to_string(),
                            ));
                        }
                        (ext_fields[0].value, ext_fields[2])
                    } else {
                        (ext_fields[0].value, ext_fields[1])
                    };
                    if value_tlv.tag != 0x04 {
                        return Err(TeeError::AttestationFailed(
                            "X.509 extension extnValue must be OCTET STRING".to_string(),
                        ));
                    }
                    if oid == OID_BASIC_CONSTRAINTS {
                        if basic_constraints.is_some() {
                            return Err(TeeError::AttestationFailed(
                                "duplicate X.509 BasicConstraints extension".to_string(),
                            ));
                        }
                        basic_constraints = Some(parse_basic_constraints(value_tlv.value)?);
                    } else if oid == OID_KEY_USAGE {
                        if key_cert_sign.is_some() {
                            return Err(TeeError::AttestationFailed(
                                "duplicate X.509 KeyUsage extension".to_string(),
                            ));
                        }
                        key_cert_sign = Some(parse_key_usage_cert_sign(value_tlv.value)?);
                    }
                }
            }
            _ => {
                return Err(TeeError::AttestationFailed(
                    "unexpected optional field in X.509 TBSCertificate".to_string(),
                ));
            }
        }
    }

    Ok(ParsedX509Cert {
        version,
        tbs_der: tbs.full,
        sig_alg_der: outer_sig_alg.full,
        sig_alg_oid,
        sig_alg_params,
        issuer_der: issuer.full,
        subject_der: subject.full,
        not_before,
        not_after,
        spki_der: spki.full,
        sig_bytes,
        basic_constraints,
        key_cert_sign,
    })
}

fn validate_validity(cert: &ParsedX509Cert<'_>, now_unix_secs: i64) -> TeeResult<()> {
    if now_unix_secs < cert.not_before || now_unix_secs > cert.not_after {
        return Err(TeeError::AttestationFailed(
            "X.509 certificate is outside its validity window".to_string(),
        ));
    }
    Ok(())
}

fn validate_ca_constraints(
    cert: &ParsedX509Cert<'_>,
    subordinate_intermediate_cas: usize,
    is_pinned_root: bool,
) -> TeeResult<()> {
    if cert.version != 2 {
        return Err(TeeError::AttestationFailed(
            "CA certificate must be X.509 v3".to_string(),
        ));
    }
    let Some(bc) = cert.basic_constraints else {
        return Err(TeeError::AttestationFailed(
            "CA certificate missing BasicConstraints extension".to_string(),
        ));
    };
    if !bc.is_ca {
        return Err(TeeError::AttestationFailed(
            "non-leaf certificate BasicConstraints cA flag is not TRUE".to_string(),
        ));
    }
    if let Some(path_len) = bc.path_len
        && (subordinate_intermediate_cas as u64) > path_len
    {
        return Err(TeeError::AttestationFailed(format!(
            "CA pathLenConstraint={path_len} violated by {subordinate_intermediate_cas} subordinate intermediate CA(s)"
        )));
    }
    // RFC 5280 allows self-signed trust anchors to omit KeyUsage; for a byte-pinned
    // Root CA we reject only an explicit `keyCertSign = false`. Intermediate CAs
    // must always explicitly assert `KeyUsage.keyCertSign = true`.
    if is_pinned_root {
        if cert.key_cert_sign == Some(false) {
            return Err(TeeError::AttestationFailed(
                "pinned Root CA KeyUsage explicitly forbids keyCertSign".to_string(),
            ));
        }
    } else if cert.key_cert_sign != Some(true) {
        return Err(TeeError::AttestationFailed(
            "CA certificate missing KeyUsage keyCertSign permission".to_string(),
        ));
    }
    Ok(())
}

fn validate_leaf_constraints(cert: &ParsedX509Cert<'_>) -> TeeResult<()> {
    if cert.basic_constraints.is_some_and(|bc| bc.is_ca) {
        return Err(TeeError::AttestationFailed(
            "end-entity certificate must not assert BasicConstraints cA=TRUE".to_string(),
        ));
    }
    Ok(())
}

fn extract_ec_spki<'a>(
    spki_der: &'a [u8],
    curve_oid: &[u8],
    expected_point_len: usize,
    curve_label: &str,
) -> TeeResult<&'a [u8]> {
    let spki_fields = read_exact_sequence(spki_der)?;
    if spki_fields.len() != 2 {
        return Err(TeeError::AttestationFailed(
            "X.509 SubjectPublicKeyInfo must have 2 fields".to_string(),
        ));
    }
    let alg_fields = read_exact_sequence(spki_fields[0].full)?;
    if alg_fields.len() != 2
        || alg_fields[0].tag != 0x06
        || alg_fields[0].value != OID_EC_PUBLIC_KEY
        || alg_fields[1].tag != 0x06
        || alg_fields[1].value != curve_oid
    {
        return Err(TeeError::AttestationFailed(format!(
            "X.509 certificate public key is not {curve_label}"
        )));
    }
    let pk_bits = spki_fields[1];
    if pk_bits.tag != 0x03 || pk_bits.value.first().copied() != Some(0x00) {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 subjectPublicKey BIT STRING".to_string(),
        ));
    }
    let point = &pk_bits.value[1..];
    if point.len() != expected_point_len || point[0] != 0x04 {
        return Err(TeeError::AttestationFailed(format!(
            "expected {expected_point_len}-byte uncompressed {curve_label} public key"
        )));
    }
    Ok(point)
}

fn extract_rsa_spki(spki_der: &[u8], min_modulus_bytes: usize) -> TeeResult<&[u8]> {
    let spki_fields = read_exact_sequence(spki_der)?;
    if spki_fields.len() != 2 {
        return Err(TeeError::AttestationFailed(
            "X.509 RSA SubjectPublicKeyInfo must have 2 fields".to_string(),
        ));
    }
    let alg_fields = read_exact_sequence(spki_fields[0].full)?;
    if alg_fields.len() != 2
        || alg_fields[0].tag != 0x06
        || alg_fields[0].value != OID_RSA_ENCRYPTION
        || alg_fields[1].tag != 0x05
        || !alg_fields[1].value.is_empty()
    {
        return Err(TeeError::AttestationFailed(
            "X.509 certificate public key is not rsaEncryption".to_string(),
        ));
    }
    let pk_bits = spki_fields[1];
    if pk_bits.tag != 0x03 || pk_bits.value.first().copied() != Some(0x00) {
        return Err(TeeError::AttestationFailed(
            "invalid X.509 RSA subjectPublicKey BIT STRING".to_string(),
        ));
    }
    let rsa_pub_der = &pk_bits.value[1..];
    let rsa_fields = read_exact_sequence(rsa_pub_der)?;
    if rsa_fields.len() != 2 || rsa_fields[0].tag != 0x02 || rsa_fields[1].tag != 0x02 {
        return Err(TeeError::AttestationFailed(
            "invalid DER RSAPublicKey structure".to_string(),
        ));
    }
    let mod_bytes = rsa_fields[0].value;
    let sig_mod_bytes = if mod_bytes.first() == Some(&0x00) {
        &mod_bytes[1..]
    } else {
        mod_bytes
    };
    if sig_mod_bytes.len() < min_modulus_bytes || sig_mod_bytes.len() > MAX_AMD_RSA_MODULUS_BYTES {
        return Err(TeeError::AttestationFailed(format!(
            "RSA modulus size {} bytes outside expected [{min_modulus_bytes}, {MAX_AMD_RSA_MODULUS_BYTES}]",
            sig_mod_bytes.len()
        )));
    }
    Ok(rsa_pub_der)
}

fn validate_ecdsa_sig_alg(cert: &ParsedX509Cert<'_>, expected_oid: &[u8]) -> TeeResult<()> {
    if cert.sig_alg_oid != expected_oid || cert.sig_alg_params.is_some() {
        return Err(TeeError::AttestationFailed(
            "X.509 signatureAlgorithm does not match expected ECDSA OID".to_string(),
        ));
    }
    Ok(())
}

/// Validates RFC 4055 `RSASSA-PSS-params` strictly requires SHA-384,
/// MGF1-SHA-384, saltLength=48, and trailerField=1 (default or explicit),
/// matching AMD SEV-SNP Publication #57230.
fn validate_rsassa_pss_sha384_alg(cert: &ParsedX509Cert<'_>) -> TeeResult<()> {
    if cert.sig_alg_oid != OID_RSASSA_PSS {
        return Err(TeeError::AttestationFailed(format!(
            "AMD SEV-SNP certificate signatureAlgorithm must be id-RSASSA-PSS (got {} bytes)",
            cert.sig_alg_der.len()
        )));
    }
    let Some(params) = cert.sig_alg_params else {
        return Err(TeeError::AttestationFailed(
            "AMD SEV-SNP RSASSA-PSS certificate missing explicit SHA-384 parameters".to_string(),
        ));
    };
    let fields = read_exact_sequence(params.full)?;
    let mut hash_ok = false;
    let mut mgf_ok = false;
    let mut salt_ok = false;
    let mut trailer_ok = true;
    for field in fields {
        match field.tag {
            0xa0 => {
                let alg = read_exact_sequence(field.value)?;
                if alg.is_empty() || alg[0].tag != 0x06 || alg[0].value != OID_SHA384 {
                    return Err(TeeError::AttestationFailed(
                        "RSASSA-PSS hashAlgorithm must be SHA-384".to_string(),
                    ));
                }
                if alg.len() == 2 && (alg[1].tag != 0x05 || !alg[1].value.is_empty()) {
                    return Err(TeeError::AttestationFailed(
                        "RSASSA-PSS hashAlgorithm params must be NULL".to_string(),
                    ));
                }
                hash_ok = true;
            }
            0xa1 => {
                let alg = read_exact_sequence(field.value)?;
                if alg.len() != 2 || alg[0].tag != 0x06 || alg[0].value != OID_MGF1 {
                    return Err(TeeError::AttestationFailed(
                        "RSASSA-PSS maskGenAlgorithm must be MGF1".to_string(),
                    ));
                }
                let inner = read_exact_sequence(alg[1].full)?;
                if inner.is_empty() || inner[0].tag != 0x06 || inner[0].value != OID_SHA384 {
                    return Err(TeeError::AttestationFailed(
                        "RSASSA-PSS MGF1 digest must be SHA-384".to_string(),
                    ));
                }
                mgf_ok = true;
            }
            0xa2 => {
                let mut sp = 0usize;
                let salt_int = read_der_tlv(field.value, &mut sp)?;
                if sp != field.value.len() || salt_int.tag != 0x02 {
                    return Err(TeeError::AttestationFailed(
                        "invalid RSASSA-PSS saltLength".to_string(),
                    ));
                }
                let salt_len = parse_der_nonneg_u64(salt_int.value)?;
                if salt_len != 48 {
                    return Err(TeeError::AttestationFailed(format!(
                        "AMD SEV-SNP RSASSA-PSS saltLength must be 48, got {salt_len}"
                    )));
                }
                salt_ok = true;
            }
            0xa3 => {
                let mut tp = 0usize;
                let tr_int = read_der_tlv(field.value, &mut tp)?;
                if tp != field.value.len() || tr_int.tag != 0x02 {
                    return Err(TeeError::AttestationFailed(
                        "invalid RSASSA-PSS trailerField".to_string(),
                    ));
                }
                trailer_ok = parse_der_nonneg_u64(tr_int.value)? == 1;
            }
            _ => {
                return Err(TeeError::AttestationFailed(
                    "unexpected field in RSASSA-PSS-params".to_string(),
                ));
            }
        }
    }
    if !hash_ok || !mgf_ok || !salt_ok || !trailer_ok {
        return Err(TeeError::AttestationFailed(
            "AMD SEV-SNP RSASSA-PSS parameters must specify SHA-384, MGF1-SHA-384, saltLength=48, trailerField=1"
                .to_string(),
        ));
    }
    Ok(())
}

fn verify_sig_by(
    child: &ParsedX509Cert<'_>,
    issuer_pubkey: &[u8],
    alg: &'static dyn VerificationAlgorithm,
) -> TeeResult<()> {
    UnparsedPublicKey::new(alg, issuer_pubkey)
        .verify(child.tbs_der, child.sig_bytes)
        .map_err(|_| {
            TeeError::AttestationFailed(
                "X.509 certificate signature verification failed".to_string(),
            )
        })
}

fn verify_ec_chain_pinned_at(
    pinned_root_der: &[u8],
    cabundle_root_first: &[&[u8]],
    leaf_der: &[u8],
    curve_oid: &[u8],
    point_len: usize,
    curve_label: &str,
    sig_alg_oid: &[u8],
    alg: &'static ring::signature::EcdsaVerificationAlgorithm,
    now_unix_secs: i64,
) -> TeeResult<Vec<u8>> {
    let Some(&root_der) = cabundle_root_first.first() else {
        return Err(TeeError::AttestationFailed(
            "certificate chain bundle is empty".to_string(),
        ));
    };
    if root_der != pinned_root_der {
        return Err(TeeError::AttestationFailed(
            "certificate chain root does not match pinned Root CA DER".to_string(),
        ));
    }
    let root = parse_x509_cert(root_der)?;
    validate_validity(&root, now_unix_secs)?;
    validate_ecdsa_sig_alg(&root, sig_alg_oid)?;
    if root.issuer_der != root.subject_der {
        return Err(TeeError::AttestationFailed(
            "Root CA certificate issuer does not match subject".to_string(),
        ));
    }
    let intermediates = &cabundle_root_first[1..];
    validate_ca_constraints(&root, intermediates.len(), true)?;
    let root_pk = extract_ec_spki(root.spki_der, curve_oid, point_len, curve_label)?;
    verify_sig_by(&root, root_pk, alg)?;

    let mut parent_pk = root_pk;
    let mut parent_subject = root.subject_der;
    for (idx, &cert_der) in intermediates.iter().enumerate() {
        let cert = parse_x509_cert(cert_der)?;
        validate_validity(&cert, now_unix_secs)?;
        validate_ecdsa_sig_alg(&cert, sig_alg_oid)?;
        if cert.issuer_der != parent_subject {
            return Err(TeeError::AttestationFailed(
                "intermediate CA issuer does not match parent subject".to_string(),
            ));
        }
        let subordinate = intermediates.len() - 1 - idx;
        validate_ca_constraints(&cert, subordinate, false)?;
        let cert_pk = extract_ec_spki(cert.spki_der, curve_oid, point_len, curve_label)?;
        verify_sig_by(&cert, parent_pk, alg)?;
        parent_pk = cert_pk;
        parent_subject = cert.subject_der;
    }

    let leaf = parse_x509_cert(leaf_der)?;
    validate_validity(&leaf, now_unix_secs)?;
    validate_ecdsa_sig_alg(&leaf, sig_alg_oid)?;
    if leaf.issuer_der != parent_subject {
        return Err(TeeError::AttestationFailed(
            "leaf certificate issuer does not match parent CA subject".to_string(),
        ));
    }
    validate_leaf_constraints(&leaf)?;
    let leaf_pk = extract_ec_spki(leaf.spki_der, curve_oid, point_len, curve_label)?;
    verify_sig_by(&leaf, parent_pk, alg)?;
    Ok(leaf_pk.to_vec())
}

/// Verifies a root-to-leaf P-384 certificate bundle (`cabundle = [root, ..., intermediate]`)
/// ending at `leaf_der` against an exact byte-pinned Root CA DER, returning the
/// verified leaf P-384 uncompressed public key bytes.
pub fn verify_p384_chain_pinned(
    pinned_root_der: &[u8],
    cabundle_root_first: &[&[u8]],
    leaf_der: &[u8],
) -> TeeResult<Vec<u8>> {
    verify_ec_chain_pinned_at(
        pinned_root_der,
        cabundle_root_first,
        leaf_der,
        OID_SECP384R1,
        97,
        "EC P-384 (secp384r1)",
        OID_ECDSA_WITH_SHA384,
        &ECDSA_P384_SHA384_ASN1,
        current_unix_secs(),
    )
}

/// Verifies a root-to-leaf P-256 certificate bundle (`cabundle = [root, ..., intermediate]`)
/// ending at `leaf_der` against an exact byte-pinned Root CA DER, returning the
/// verified leaf P-256 uncompressed public key bytes.
pub fn verify_p256_chain_pinned(
    pinned_root_der: &[u8],
    cabundle_root_first: &[&[u8]],
    leaf_der: &[u8],
) -> TeeResult<Vec<u8>> {
    verify_ec_chain_pinned_at(
        pinned_root_der,
        cabundle_root_first,
        leaf_der,
        OID_SECP256R1,
        65,
        "EC P-256 (secp256r1)",
        OID_ECDSA_WITH_SHA256,
        &ECDSA_P256_SHA256_ASN1,
        current_unix_secs(),
    )
}

/// Verifies the AMD SEV-SNP certificate chain per Publication #57230:
/// `ARK (RSA-4096 PSS SHA-384, self-signed) -> ASK (RSA-4096 PSS SHA-384) ->
/// VCEK (EC P-384 leaf signed by ASK via RSA-4096 PSS SHA-384)`.
pub fn verify_amd_sev_snp_chain_pinned_at(
    pinned_ark_der: &[u8],
    ask_der: &[u8],
    vcek_der: &[u8],
    now_unix_secs: i64,
) -> TeeResult<Vec<u8>> {
    let ark = parse_x509_cert(pinned_ark_der)?;
    validate_validity(&ark, now_unix_secs)?;
    validate_rsassa_pss_sha384_alg(&ark)?;
    if ark.issuer_der != ark.subject_der {
        return Err(TeeError::AttestationFailed(
            "AMD ARK root certificate issuer does not match subject".to_string(),
        ));
    }
    validate_ca_constraints(&ark, 1, true)?;
    let ark_rsa_pk = extract_rsa_spki(ark.spki_der, MIN_AMD_RSA_MODULUS_BYTES)?;
    verify_sig_by(&ark, ark_rsa_pk, &RSA_PSS_2048_8192_SHA384)?;

    let ask = parse_x509_cert(ask_der)?;
    validate_validity(&ask, now_unix_secs)?;
    validate_rsassa_pss_sha384_alg(&ask)?;
    if ask.issuer_der != ark.subject_der {
        return Err(TeeError::AttestationFailed(
            "AMD ASK certificate issuer does not match ARK subject".to_string(),
        ));
    }
    validate_ca_constraints(&ask, 0, false)?;
    let ask_rsa_pk = extract_rsa_spki(ask.spki_der, MIN_AMD_RSA_MODULUS_BYTES)?;
    verify_sig_by(&ask, ark_rsa_pk, &RSA_PSS_2048_8192_SHA384)?;

    let vcek = parse_x509_cert(vcek_der)?;
    validate_validity(&vcek, now_unix_secs)?;
    validate_rsassa_pss_sha384_alg(&vcek)?;
    if vcek.issuer_der != ask.subject_der {
        return Err(TeeError::AttestationFailed(
            "AMD VCEK certificate issuer does not match ASK subject".to_string(),
        ));
    }
    validate_leaf_constraints(&vcek)?;
    let vcek_p384_pk = extract_ec_spki(vcek.spki_der, OID_SECP384R1, 97, "EC P-384 (secp384r1)")?;
    verify_sig_by(&vcek, ask_rsa_pk, &RSA_PSS_2048_8192_SHA384)?;
    Ok(vcek_p384_pk.to_vec())
}

fn decode_pem_certificates(pem_bytes: &[u8]) -> TeeResult<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(pem_bytes).map_err(|_| {
        TeeError::AttestationFailed("DCAP cert_data PEM chain is not valid UTF-8".to_string())
    })?;
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start + BEGIN.len()..];
        let Some(end) = after_begin.find(END) else {
            return Err(TeeError::AttestationFailed(
                "unterminated PEM CERTIFICATE block in DCAP quote".to_string(),
            ));
        };
        let b64: String = after_begin[..end]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let der = neo_cryptography::Base64::decode(&b64).map_err(|e| {
            TeeError::AttestationFailed(format!("invalid Base64 in DCAP PEM certificate: {e}"))
        })?;
        certs.push(der);
        rest = &after_begin[end + END.len()..];
    }
    if certs.len() < 2 {
        return Err(TeeError::AttestationFailed(
            "DCAP PEM chain must contain at least leaf and root certificates".to_string(),
        ));
    }
    Ok(certs)
}

/// Shared pure-Rust Intel DCAP v3/v4 `QEReportCertificationData` verifier.
fn verify_dcap_qecd_inner(
    pinned_intel_root_ca_der: &[u8],
    signed_prefix: &[u8],
    quote_sig: &[u8],
    attest_key_xy: &[u8],
    qecd: &[u8],
) -> TeeResult<bool> {
    if qecd.len() < QE_REPORT_LEN + 64 + 2 {
        return Err(TeeError::AttestationFailed(
            "DCAP QEReportCertificationData too short".to_string(),
        ));
    }
    let qe_report = &qecd[0..QE_REPORT_LEN];
    let qe_report_sig = &qecd[QE_REPORT_LEN..QE_REPORT_LEN + 64];
    let auth_len_off = QE_REPORT_LEN + 64;
    let auth_len = u16::from_le_bytes([qecd[auth_len_off], qecd[auth_len_off + 1]]) as usize;
    let auth_start = auth_len_off + 2;
    let auth_end = auth_start
        .checked_add(auth_len)
        .ok_or_else(|| TeeError::AttestationFailed("DCAP qe_auth_data overflow".to_string()))?;
    let qe_auth_data = qecd
        .get(auth_start..auth_end)
        .ok_or_else(|| TeeError::AttestationFailed("truncated DCAP qe_auth_data".to_string()))?;
    if qecd.len() < auth_end + 6 {
        return Err(TeeError::AttestationFailed(
            "truncated DCAP PCK cert data header".to_string(),
        ));
    }
    let pck_type = u16::from_le_bytes([qecd[auth_end], qecd[auth_end + 1]]);
    if pck_type != 5 {
        return Err(TeeError::AttestationFailed(format!(
            "unsupported DCAP PCK cert_data_type {pck_type} (expected 5 = PEM chain)"
        )));
    }
    let pck_len = u32::from_le_bytes(qecd[auth_end + 2..auth_end + 6].try_into().unwrap()) as usize;
    let pem_start = auth_end.checked_add(6).ok_or_else(|| {
        TeeError::AttestationFailed("DCAP PCK header offset overflow".to_string())
    })?;
    let pem_end = pem_start
        .checked_add(pck_len)
        .ok_or_else(|| TeeError::AttestationFailed("DCAP PCK length overflow".to_string()))?;
    let pem_bytes = qecd
        .get(pem_start..pem_end)
        .ok_or_else(|| TeeError::AttestationFailed("truncated DCAP PCK PEM chain".to_string()))?;

    let certs = decode_pem_certificates(pem_bytes)?;
    let (leaf_der, root_first): (&[u8], Vec<&[u8]>) =
        if certs.last().map(Vec::as_slice) == Some(pinned_intel_root_ca_der) {
            // Standard Intel DCAP order: `[Leaf, Intermediate..., Root]`.
            (
                &certs[0],
                certs[1..].iter().rev().map(Vec::as_slice).collect(),
            )
        } else if certs.first().map(Vec::as_slice) == Some(pinned_intel_root_ca_der) {
            // Forward PCCS order: `[Root, Intermediate..., Leaf]`.
            let last_idx = certs.len() - 1;
            (
                &certs[last_idx],
                certs[..last_idx].iter().map(Vec::as_slice).collect(),
            )
        } else {
            return Err(TeeError::AttestationFailed(
                "DCAP PEM chain root does not match pinned Root CA DER at either end".to_string(),
            ));
        };
    let pck_leaf_pk = verify_p256_chain_pinned(pinned_intel_root_ca_der, &root_first, leaf_der)?;

    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &pck_leaf_pk)
        .verify(qe_report, qe_report_sig)
        .map_err(|_| {
            TeeError::AttestationFailed(
                "DCAP QE Report ECDSA P-256 signature verification failed".to_string(),
            )
        })?;

    let mut binding_input = Vec::with_capacity(64 + qe_auth_data.len());
    binding_input.extend_from_slice(attest_key_xy);
    binding_input.extend_from_slice(qe_auth_data);
    let expected_digest = neo_cryptography::Crypto::sha256(&binding_input);
    let qe_report_data = &qe_report[QE_REPORT_DATA_OFF..QE_REPORT_DATA_OFF + 64];
    if qe_report_data[0..32] != expected_digest || qe_report_data[32..64].iter().any(|&b| b != 0) {
        return Err(TeeError::AttestationFailed(
            "DCAP QE report_data does not match SHA256(attestation_key || qe_auth_data)"
                .to_string(),
        ));
    }

    let mut ak_uncompressed = [0u8; 65];
    ak_uncompressed[0] = 0x04;
    ak_uncompressed[1..].copy_from_slice(attest_key_xy);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &ak_uncompressed)
        .verify(signed_prefix, quote_sig)
        .map_err(|_| {
            TeeError::AttestationFailed(
                "DCAP Quote body ECDSA P-256 signature verification failed".to_string(),
            )
        })?;
    Ok(true)
}

/// SGX Quote v3 layout (`sgx_ql_ecdsa_sig_data_t`): `qecd` starts directly at byte 128.
fn verify_dcap_qecd_v3_p256(
    pinned_intel_root_ca_der: &[u8],
    signed_prefix: &[u8],
    sig_data: &[u8],
) -> TeeResult<bool> {
    if sig_data.len() < 128 {
        return Err(TeeError::AttestationFailed(
            "DCAP v3 signature_data too short".to_string(),
        ));
    }
    verify_dcap_qecd_inner(
        pinned_intel_root_ca_der,
        signed_prefix,
        &sig_data[0..64],
        &sig_data[64..128],
        &sig_data[128..],
    )
}

/// Quote v4 layout (`sgx_ql_ecdsa_sig_data_t` v4): outer `cert_data_type == 6` TLV wraps `qecd`.
fn verify_dcap_qecd_v4_p256(
    pinned_intel_root_ca_der: &[u8],
    signed_prefix: &[u8],
    sig_data: &[u8],
) -> TeeResult<bool> {
    if sig_data.len() < 134 {
        return Err(TeeError::AttestationFailed(
            "DCAP v4 signature_data too short".to_string(),
        ));
    }
    let outer_cert_type = u16::from_le_bytes([sig_data[128], sig_data[129]]);
    if outer_cert_type != 6 {
        return Err(TeeError::AttestationFailed(format!(
            "unsupported DCAP cert_data_type {outer_cert_type} (expected 6 = QE Report cert data)"
        )));
    }
    let outer_cert_size = u32::from_le_bytes(sig_data[130..134].try_into().unwrap()) as usize;
    let qecd_end = 134usize
        .checked_add(outer_cert_size)
        .ok_or_else(|| TeeError::AttestationFailed("DCAP outer_cert_size overflow".to_string()))?;
    let qecd = sig_data.get(134..qecd_end).ok_or_else(|| {
        TeeError::AttestationFailed("truncated DCAP QEReportCertificationData".to_string())
    })?;
    verify_dcap_qecd_inner(
        pinned_intel_root_ca_der,
        signed_prefix,
        &sig_data[0..64],
        &sig_data[64..128],
        qecd,
    )
}

/// Pure-Rust Intel SGX Quote v3/v4 (`ISVReport`, 384B) DCAP cryptographic chain
/// verifier (replaces `libloading` / `libsgx_dcap_quoteverify.so` for offline
/// and cross-platform verification, including `wasm32`).
#[derive(Clone)]
pub struct IntelSgxDcapVerifier {
    pinned_intel_root_ca_der: Vec<u8>,
}

impl std::fmt::Debug for IntelSgxDcapVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntelSgxDcapVerifier")
            .field("pinned_root_len", &self.pinned_intel_root_ca_der.len())
            .finish()
    }
}

impl IntelSgxDcapVerifier {
    /// Constructs an SGX Quote v3 DCAP verifier anchored strictly to
    /// `pinned_intel_root_ca_der`.
    #[must_use]
    pub fn new(pinned_intel_root_ca_der: Vec<u8>) -> Self {
        Self {
            pinned_intel_root_ca_der,
        }
    }
}

impl ChainVerifier for IntelSgxDcapVerifier {
    fn verify_chain(&self, backend: TeeBackend, raw_evidence: &[u8]) -> TeeResult<bool> {
        if backend != TeeBackend::IntelSgx {
            return Err(TeeError::AttestationFailed(format!(
                "IntelSgxDcapVerifier cannot verify backend '{backend}'"
            )));
        }
        if raw_evidence.len() < SGX_SIGNED_PREFIX_LEN + 4 {
            return Err(TeeError::AttestationFailed(
                "SGX Quote v3 too short".to_string(),
            ));
        }
        let version = u16::from_le_bytes([raw_evidence[0], raw_evidence[1]]);
        let att_key_type = u16::from_le_bytes([raw_evidence[2], raw_evidence[3]]);
        let tee_type = u32::from_le_bytes(raw_evidence[4..8].try_into().unwrap());
        if !matches!(version, 3 | 4) || att_key_type != 2 || tee_type != 0 {
            return Err(TeeError::AttestationFailed(format!(
                "unsupported SGX quote header (version={version}, att_key_type={att_key_type}, tee_type={tee_type:#x})"
            )));
        }
        let sig_len = u32::from_le_bytes(
            raw_evidence[SGX_SIGNED_PREFIX_LEN..SGX_SIGNED_PREFIX_LEN + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let sig_start = SGX_SIGNED_PREFIX_LEN + 4;
        let sig_end = sig_start.checked_add(sig_len).ok_or_else(|| {
            TeeError::AttestationFailed("SGX Quote signature_data length overflow".to_string())
        })?;
        let sig_data = raw_evidence.get(sig_start..sig_end).ok_or_else(|| {
            TeeError::AttestationFailed("truncated SGX Quote signature_data".to_string())
        })?;
        if version == 3 {
            verify_dcap_qecd_v3_p256(
                &self.pinned_intel_root_ca_der,
                &raw_evidence[0..SGX_SIGNED_PREFIX_LEN],
                sig_data,
            )
        } else {
            verify_dcap_qecd_v4_p256(
                &self.pinned_intel_root_ca_der,
                &raw_evidence[0..SGX_SIGNED_PREFIX_LEN],
                sig_data,
            )
        }
    }
}

/// Pure-Rust Intel TDX Quote v4 (`TD10`) DCAP cryptographic chain verifier
/// (P-256 PCK chain + QE report signature + `report_data` hash binding + quote
/// body signature, zero `libloading` / C++ dynamic libraries).
#[derive(Clone)]
pub struct IntelTdxDcapVerifier {
    pinned_intel_root_ca_der: Vec<u8>,
}

impl std::fmt::Debug for IntelTdxDcapVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntelTdxDcapVerifier")
            .field("pinned_root_len", &self.pinned_intel_root_ca_der.len())
            .finish()
    }
}

impl IntelTdxDcapVerifier {
    /// Constructs a TDX DCAP verifier anchored strictly to `pinned_intel_root_ca_der`.
    #[must_use]
    pub fn new(pinned_intel_root_ca_der: Vec<u8>) -> Self {
        Self {
            pinned_intel_root_ca_der,
        }
    }
}

impl ChainVerifier for IntelTdxDcapVerifier {
    fn verify_chain(&self, backend: TeeBackend, raw_evidence: &[u8]) -> TeeResult<bool> {
        if backend != TeeBackend::IntelTdx {
            return Err(TeeError::AttestationFailed(format!(
                "IntelTdxDcapVerifier cannot verify backend '{backend}'"
            )));
        }
        let parsed = parse_tdx_quote_v4(raw_evidence)?;
        if parsed.attestation_key_type != 2 {
            return Err(TeeError::AttestationFailed(format!(
                "unsupported TDX attestation_key_type {} (expected 2 = ECDSA-P256)",
                parsed.attestation_key_type
            )));
        }
        let sig_start = TDX_SIGNED_PREFIX_LEN + 4;
        let sig_end = sig_start
            .checked_add(parsed.signature_data_len as usize)
            .ok_or_else(|| {
                TeeError::AttestationFailed(
                    "TDX Quote v4 signature_data length overflow".to_string(),
                )
            })?;
        let sig_data = raw_evidence.get(sig_start..sig_end).ok_or_else(|| {
            TeeError::AttestationFailed("truncated TDX Quote v4 signature_data".to_string())
        })?;
        verify_dcap_qecd_v4_p256(
            &self.pinned_intel_root_ca_der,
            &raw_evidence[0..TDX_SIGNED_PREFIX_LEN],
            sig_data,
        )
    }
}

fn cbor_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n <= 23 {
        out.push(m | n as u8);
    } else if n <= 0xff {
        out.push(m | 24);
        out.push(n as u8);
    } else if n <= 0xffff {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= 0xffff_ffff {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn build_cose_sign1_sig_structure(protected: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + protected.len() + payload.len());
    // RFC 8152 Sig_structure = ["Signature1", body_protected, external_aad(h''), payload]
    cbor_head(&mut out, 4, 4);
    cbor_head(&mut out, 3, 10);
    out.extend_from_slice(b"Signature1");
    cbor_head(&mut out, 2, protected.len() as u64);
    out.extend_from_slice(protected);
    cbor_head(&mut out, 2, 0);
    cbor_head(&mut out, 2, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

/// Pure-Rust AWS Nitro Enclaves cryptographic chain verifier (`COSE_Sign1` ES384
/// + X.509 P-384 `cabundle` pinned to an explicit AWS Nitro Root-G1 CA DER).
#[derive(Clone)]
pub struct AwsNitroChainVerifier {
    pinned_root_ca_der: Vec<u8>,
}

impl std::fmt::Debug for AwsNitroChainVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsNitroChainVerifier")
            .field("pinned_root_ca_len", &self.pinned_root_ca_der.len())
            .finish()
    }
}

impl AwsNitroChainVerifier {
    /// Constructs a verifier anchored strictly to `pinned_root_ca_der`.
    #[must_use]
    pub fn new(pinned_root_ca_der: Vec<u8>) -> Self {
        Self { pinned_root_ca_der }
    }
}

impl ChainVerifier for AwsNitroChainVerifier {
    fn verify_chain(&self, backend: TeeBackend, raw_evidence: &[u8]) -> TeeResult<bool> {
        if backend != TeeBackend::AwsNitro {
            return Err(TeeError::AttestationFailed(format!(
                "AwsNitroChainVerifier cannot verify backend '{backend}'"
            )));
        }
        let doc = parse_nitro_cose_sign1(raw_evidence)?;
        let (protected, payload, signature) = extract_cose_sign1_parts(raw_evidence)?;
        if signature.len() != 96 {
            return Err(TeeError::AttestationFailed(format!(
                "AWS Nitro COSE_Sign1 ES384 signature must be 96 bytes, got {}",
                signature.len()
            )));
        }
        let bundle_refs: Vec<&[u8]> = doc.cabundle.iter().map(Vec::as_slice).collect();
        let leaf_pk =
            verify_p384_chain_pinned(&self.pinned_root_ca_der, &bundle_refs, &doc.certificate)?;
        let sig_structure = build_cose_sign1_sig_structure(&protected, &payload);
        UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, &leaf_pk)
            .verify(&sig_structure, &signature)
            .map_err(|_| {
                TeeError::AttestationFailed(
                    "AWS Nitro COSE_Sign1 ECDSA P-384 signature verification failed".to_string(),
                )
            })?;
        Ok(true)
    }
}

/// Pure-Rust AMD SEV-SNP cryptographic chain verifier (`ARK -> ASK -> VCEK`
/// RSA-4096 PSS SHA-384 CAs signing an ECDSA P-384 VCEK leaf, pinned to an
/// explicit AMD ARK Root DER + report signature).
#[derive(Clone)]
pub struct AmdSevSnpChainVerifier {
    pinned_ark_der: Vec<u8>,
    ask_der: Vec<u8>,
    vcek_der: Vec<u8>,
}

impl std::fmt::Debug for AmdSevSnpChainVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmdSevSnpChainVerifier")
            .field("pinned_ark_len", &self.pinned_ark_der.len())
            .field("ask_len", &self.ask_der.len())
            .field("vcek_len", &self.vcek_der.len())
            .finish()
    }
}

impl AmdSevSnpChainVerifier {
    /// Constructs a verifier anchored to `pinned_ark_der` with its `ASK` and
    /// `VCEK` certificates (DER-encoded).
    #[must_use]
    pub fn new(pinned_ark_der: Vec<u8>, ask_der: Vec<u8>, vcek_der: Vec<u8>) -> Self {
        Self {
            pinned_ark_der,
            ask_der,
            vcek_der,
        }
    }
}

fn decode_snp_p384_signature(report: &[u8]) -> TeeResult<[u8; 96]> {
    if report.len() != SEV_SNP_REPORT_LEN {
        return Err(TeeError::AttestationFailed(
            "invalid SEV-SNP report length".to_string(),
        ));
    }
    // AMD SEV-SNP ABI: r at 672..744 (72 bytes LE), s at 744..816 (72 bytes LE).
    let r_le = &report[672..744];
    let s_le = &report[744..816];
    // Upper 24 bytes must be strictly zero for P-384 (prevents malleability).
    if r_le[48..].iter().any(|&b| b != 0) || s_le[48..].iter().any(|&b| b != 0) {
        return Err(TeeError::AttestationFailed(
            "AMD SEV-SNP P-384 signature contains non-zero upper padding bytes".to_string(),
        ));
    }
    let mut sig_be = [0u8; 96];
    for i in 0..48 {
        sig_be[i] = r_le[47 - i];
        sig_be[48 + i] = s_le[47 - i];
    }
    Ok(sig_be)
}

impl ChainVerifier for AmdSevSnpChainVerifier {
    fn verify_chain(&self, backend: TeeBackend, raw_evidence: &[u8]) -> TeeResult<bool> {
        if backend != TeeBackend::AmdSevSnp {
            return Err(TeeError::AttestationFailed(format!(
                "AmdSevSnpChainVerifier cannot verify backend '{backend}'"
            )));
        }
        let parsed = parse_sev_snp_report(raw_evidence)?;
        if parsed.signature_algo != 1 {
            return Err(TeeError::AttestationFailed(format!(
                "unsupported AMD SEV-SNP signature_algo {} (expected 1 = ECDSA P-384)",
                parsed.signature_algo
            )));
        }
        let vcek_pk = verify_amd_sev_snp_chain_pinned_at(
            &self.pinned_ark_der,
            &self.ask_der,
            &self.vcek_der,
            current_unix_secs(),
        )?;
        let sig_be = decode_snp_p384_signature(raw_evidence)?;
        UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, &vcek_pk)
            .verify(&raw_evidence[0..672], &sig_be)
            .map_err(|_| {
                TeeError::AttestationFailed(
                    "AMD SEV-SNP ECDSA P-384 report signature verification failed".to_string(),
                )
            })?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tee::providers::{
        AmdSevSnpProvider, AwsNitroProvider, TeeEvidencePolicy, TeeProvider,
    };
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, IsCa, KeyPair, KeyUsagePurpose,
        PKCS_ECDSA_P384_SHA384,
    };
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair};

    fn make_p384_chain() -> (Vec<u8>, Vec<u8>, Vec<u8>, EcdsaKeyPair) {
        let mut root_params = CertificateParams::new(vec!["Neo Test Root CA".into()]);
        root_params.alg = &PKCS_ECDSA_P384_SHA384;
        root_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let root_cert = Certificate::from_params(root_params).expect("root cert");
        let root_der = root_cert.serialize_der().expect("root der");

        let mut int_params = CertificateParams::new(vec!["Neo Test Intermediate CA".into()]);
        int_params.alg = &PKCS_ECDSA_P384_SHA384;
        int_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        int_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let int_cert = Certificate::from_params(int_params).expect("int cert");
        let int_der = int_cert
            .serialize_der_with_signer(&root_cert)
            .expect("int der");

        let leaf_kp = KeyPair::generate(&PKCS_ECDSA_P384_SHA384).expect("leaf kp");
        let leaf_pkcs8 = leaf_kp.serialize_der();
        let mut leaf_params = CertificateParams::new(vec!["Neo Test Leaf".into()]);
        leaf_params.alg = &PKCS_ECDSA_P384_SHA384;
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.key_pair = Some(leaf_kp);
        let leaf_cert = Certificate::from_params(leaf_params).expect("leaf cert");
        let leaf_der = leaf_cert
            .serialize_der_with_signer(&int_cert)
            .expect("leaf der");

        let rng = SystemRandom::new();
        let signer = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &leaf_pkcs8, &rng)
            .expect("ring p384 signer");
        (root_der, int_der, leaf_der, signer)
    }

    fn cbor_bytes(out: &mut Vec<u8>, b: &[u8]) {
        cbor_head(out, 2, b.len() as u64);
        out.extend_from_slice(b);
    }

    fn cbor_text(out: &mut Vec<u8>, s: &str) {
        cbor_head(out, 3, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn aws_nitro_chain_verifier_validates_real_p384_cose_sign1_and_rejects_tampering() {
        let (root_der, int_der, leaf_der, leaf_signer) = make_p384_chain();
        let mut payload = Vec::new();
        cbor_head(&mut payload, 5, 6);
        cbor_text(&mut payload, "module_id");
        cbor_text(&mut payload, "i-verified-nitro");
        cbor_text(&mut payload, "digest");
        cbor_text(&mut payload, "SHA384");
        cbor_text(&mut payload, "timestamp");
        cbor_head(&mut payload, 0, 1_700_000_000_000);
        cbor_text(&mut payload, "pcrs");
        cbor_head(&mut payload, 5, 1);
        cbor_head(&mut payload, 0, 0);
        cbor_bytes(&mut payload, &[0xAB; 48]);
        cbor_text(&mut payload, "certificate");
        cbor_bytes(&mut payload, &leaf_der);
        cbor_text(&mut payload, "cabundle");
        cbor_head(&mut payload, 4, 2);
        cbor_bytes(&mut payload, &root_der);
        cbor_bytes(&mut payload, &int_der);

        let protected = [0xa1u8, 0x01, 0x38, 0x22];
        let sig_structure = build_cose_sign1_sig_structure(&protected, &payload);
        let rng = SystemRandom::new();
        let sig = leaf_signer.sign(&rng, &sig_structure).expect("sign cose");
        assert_eq!(sig.as_ref().len(), 96);

        let mut cose = Vec::new();
        cbor_head(&mut cose, 6, 18);
        cbor_head(&mut cose, 4, 4);
        cbor_bytes(&mut cose, &protected);
        cbor_head(&mut cose, 5, 0);
        cbor_bytes(&mut cose, &payload);
        cbor_bytes(&mut cose, sig.as_ref());

        // Strict default policy (`require_crypto_chain_verified = true`) PASSES!
        let provider = AwsNitroProvider::new()
            .with_chain_verifier(std::sync::Arc::new(AwsNitroChainVerifier::new(root_der)));
        let m = provider
            .verify_evidence(&cose, &TeeEvidencePolicy::default())
            .expect("real P-384 Nitro chain verifies");
        assert!(m.crypto_chain_verified);

        // Wrong pinned root fails closed.
        let (other_root, _, _, _) = make_p384_chain();
        let wrong_provider = AwsNitroProvider::new()
            .with_chain_verifier(std::sync::Arc::new(AwsNitroChainVerifier::new(other_root)));
        assert!(
            wrong_provider
                .verify_evidence(&cose, &TeeEvidencePolicy::default())
                .is_err()
        );

        // Flipping 1 signature byte fails closed.
        let mut tampered = cose;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(
            provider
                .verify_evidence(&tampered, &TeeEvidencePolicy::default())
                .is_err()
        );
    }

    #[test]
    fn intel_sgx_dcap_v3_verifier_works_without_libloading_and_rejects_tamper() {
        use crate::tee::providers::IntelSgxProvider;
        use rcgen::PKCS_ECDSA_P256_SHA256;
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, KeyPair as RingKeyPair};

        let mut root_params = CertificateParams::new(vec!["Intel SGX Root".into()]);
        root_params.alg = &PKCS_ECDSA_P256_SHA256;
        root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let root_cert = Certificate::from_params(root_params).unwrap();
        let root_der = root_cert.serialize_der().unwrap();
        let root_pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            neo_cryptography::Base64::encode(&root_der)
        );
        let pck_kp = KeyPair::generate(&PKCS_ECDSA_P256_SHA256).unwrap();
        let pck_pkcs8 = pck_kp.serialize_der();
        let mut pck_params = CertificateParams::new(vec!["Intel SGX PCK".into()]);
        pck_params.alg = &PKCS_ECDSA_P256_SHA256;
        pck_params.is_ca = IsCa::NoCa;
        pck_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        pck_params.key_pair = Some(pck_kp);
        let pck_cert = Certificate::from_params(pck_params).unwrap();
        let pck_pem = pck_cert.serialize_pem_with_signer(&root_cert).unwrap();

        let rng = SystemRandom::new();
        let pck_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pck_pkcs8, &rng).unwrap();
        let ak_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let ak_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, ak_pkcs8.as_ref(), &rng)
                .unwrap();
        let ak_xy = &ak_signer.public_key().as_ref()[1..];
        let mut qe_report = vec![0u8; QE_REPORT_LEN];
        let digest = neo_cryptography::Crypto::sha256(ak_xy);
        qe_report[QE_REPORT_DATA_OFF..QE_REPORT_DATA_OFF + 32].copy_from_slice(&digest);
        let qe_sig = pck_signer.sign(&rng, &qe_report).unwrap();
        let pem_chain = format!("{pck_pem}{root_pem}");

        let mut qecd = Vec::new();
        qecd.extend_from_slice(&qe_report);
        qecd.extend_from_slice(qe_sig.as_ref());
        qecd.extend_from_slice(&0u16.to_le_bytes()); // empty qe_auth_data
        qecd.extend_from_slice(&5u16.to_le_bytes());
        qecd.extend_from_slice(&(pem_chain.len() as u32).to_le_bytes());
        qecd.extend_from_slice(pem_chain.as_bytes());

        let mut quote = vec![0u8; SGX_SIGNED_PREFIX_LEN];
        quote[0..2].copy_from_slice(&3u16.to_le_bytes()); // SGX Quote v3
        quote[2..4].copy_from_slice(&2u16.to_le_bytes()); // ECDSA P-256
        quote[48 + 64..48 + 96].fill(0x88); // mrenclave
        quote[48 + 128..48 + 160].fill(0x99); // mrsigner
        quote[48 + 258..48 + 260].copy_from_slice(&2u16.to_le_bytes()); // isv_svn=2
        let q_sig = ak_signer.sign(&rng, &quote).unwrap();

        // Genuine SGX Quote v3 has NO outer cert_data_type == 6 TLV wrapper.
        let mut sig_data_v3 = Vec::new();
        sig_data_v3.extend_from_slice(q_sig.as_ref());
        sig_data_v3.extend_from_slice(ak_xy);
        sig_data_v3.extend_from_slice(&qecd);
        let mut quote_v3 = quote.clone();
        quote_v3.extend_from_slice(&(sig_data_v3.len() as u32).to_le_bytes());
        quote_v3.extend_from_slice(&sig_data_v3);

        let provider = IntelSgxProvider::new()
            .with_chain_verifier(std::sync::Arc::new(IntelSgxDcapVerifier::new(root_der)));
        let policy = TeeEvidencePolicy {
            expected_primary_measurement: Some(vec![0x88; 32]),
            min_svn: Some(2),
            ..TeeEvidencePolicy::default()
        };
        let m = provider
            .verify_evidence(&quote_v3, &policy)
            .expect("pure-Rust SGX Quote v3 verifies without outer type-6 TLV");
        assert!(m.crypto_chain_verified);
        assert_eq!(m.svn, Some(2));

        let mut tampered = quote_v3;
        tampered[48 + 70] ^= 0x01;
        assert!(provider.verify_evidence(&tampered, &policy).is_err());

        // SGX Quote v3 with an outer type-6 TLV must fail.
        let mut sig_data_tlv = Vec::new();
        sig_data_tlv.extend_from_slice(q_sig.as_ref());
        sig_data_tlv.extend_from_slice(ak_xy);
        sig_data_tlv.extend_from_slice(&6u16.to_le_bytes());
        sig_data_tlv.extend_from_slice(&(qecd.len() as u32).to_le_bytes());
        sig_data_tlv.extend_from_slice(&qecd);
        let mut bad_v3 = quote.clone();
        bad_v3.extend_from_slice(&(sig_data_tlv.len() as u32).to_le_bytes());
        bad_v3.extend_from_slice(&sig_data_tlv);
        assert!(provider.verify_evidence(&bad_v3, &policy).is_err());

        // SGX Quote v4 uses the outer type-6 TLV wrapper and verifies.
        let mut quote_v4 = quote;
        quote_v4[0..2].copy_from_slice(&4u16.to_le_bytes());
        let q_sig_v4 = ak_signer.sign(&rng, &quote_v4).unwrap();
        let mut sig_data_v4 = Vec::new();
        sig_data_v4.extend_from_slice(q_sig_v4.as_ref());
        sig_data_v4.extend_from_slice(ak_xy);
        sig_data_v4.extend_from_slice(&6u16.to_le_bytes());
        sig_data_v4.extend_from_slice(&(qecd.len() as u32).to_le_bytes());
        sig_data_v4.extend_from_slice(&qecd);
        quote_v4.extend_from_slice(&(sig_data_v4.len() as u32).to_le_bytes());
        quote_v4.extend_from_slice(&sig_data_v4);
        assert!(provider.verify_evidence(&quote_v4, &policy).is_ok());
    }

    #[test]
    fn intel_tdx_dcap_verifier_validates_real_p256_quote_v4_and_rejects_tamper() {
        use crate::tee::providers::IntelTdxProvider;
        use rcgen::PKCS_ECDSA_P256_SHA256;
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, KeyPair as RingKeyPair};

        let mut root_params = CertificateParams::new(vec!["Intel Test Root CA".into()]);
        root_params.alg = &PKCS_ECDSA_P256_SHA256;
        root_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let root_cert = Certificate::from_params(root_params).unwrap();
        let root_der = root_cert.serialize_der().unwrap();
        let root_pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            neo_cryptography::Base64::encode(&root_der)
        );

        let mut int_params = CertificateParams::new(vec!["Intel Test Platform CA".into()]);
        int_params.alg = &PKCS_ECDSA_P256_SHA256;
        int_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        int_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let int_cert = Certificate::from_params(int_params).unwrap();
        let int_pem = int_cert.serialize_pem_with_signer(&root_cert).unwrap();

        let pck_kp = KeyPair::generate(&PKCS_ECDSA_P256_SHA256).unwrap();
        let pck_pkcs8 = pck_kp.serialize_der();
        let mut pck_params = CertificateParams::new(vec!["Intel Test PCK Leaf".into()]);
        pck_params.alg = &PKCS_ECDSA_P256_SHA256;
        pck_params.is_ca = IsCa::NoCa;
        pck_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        pck_params.key_pair = Some(pck_kp);
        let pck_cert = Certificate::from_params(pck_params).unwrap();
        let pck_pem = pck_cert.serialize_pem_with_signer(&int_cert).unwrap();

        let rng = SystemRandom::new();
        let pck_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pck_pkcs8, &rng).unwrap();
        let ak_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let ak_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, ak_pkcs8.as_ref(), &rng)
                .unwrap();
        let ak_xy = &ak_signer.public_key().as_ref()[1..];
        assert_eq!(ak_xy.len(), 64);

        let qe_auth_data = b"neo-qe-auth";
        let mut binding = Vec::with_capacity(64 + qe_auth_data.len());
        binding.extend_from_slice(ak_xy);
        binding.extend_from_slice(qe_auth_data);
        let digest = neo_cryptography::Crypto::sha256(&binding);

        let mut qe_report = vec![0u8; QE_REPORT_LEN];
        qe_report[QE_REPORT_DATA_OFF..QE_REPORT_DATA_OFF + 32].copy_from_slice(&digest);
        let qe_sig = pck_signer.sign(&rng, &qe_report).unwrap();

        let pem_chain = format!("{pck_pem}{int_pem}{root_pem}");
        let mut qecd = Vec::new();
        qecd.extend_from_slice(&qe_report);
        qecd.extend_from_slice(qe_sig.as_ref());
        qecd.extend_from_slice(&(qe_auth_data.len() as u16).to_le_bytes());
        qecd.extend_from_slice(qe_auth_data);
        qecd.extend_from_slice(&5u16.to_le_bytes());
        qecd.extend_from_slice(&(pem_chain.len() as u32).to_le_bytes());
        qecd.extend_from_slice(pem_chain.as_bytes());

        let mut quote = vec![0u8; TDX_SIGNED_PREFIX_LEN];
        quote[0..2].copy_from_slice(&4u16.to_le_bytes());
        quote[2..4].copy_from_slice(&2u16.to_le_bytes());
        quote[4..8].copy_from_slice(&0x0000_0081u32.to_le_bytes());
        quote[48] = 4; // tee_tcb_svn[0]
        quote[48 + 136..48 + 184].fill(0x77); // mr_td
        quote[48 + 520..48 + 584].fill(0x33); // report_data
        let q_sig = ak_signer.sign(&rng, &quote).unwrap();

        let mut sig_data = Vec::new();
        sig_data.extend_from_slice(q_sig.as_ref());
        sig_data.extend_from_slice(ak_xy);
        sig_data.extend_from_slice(&6u16.to_le_bytes());
        sig_data.extend_from_slice(&(qecd.len() as u32).to_le_bytes());
        sig_data.extend_from_slice(&qecd);

        quote.extend_from_slice(&(sig_data.len() as u32).to_le_bytes());
        quote.extend_from_slice(&sig_data);

        let provider = IntelTdxProvider::new()
            .with_chain_verifier(std::sync::Arc::new(IntelTdxDcapVerifier::new(root_der)));
        let m = provider
            .verify_evidence(&quote, &TeeEvidencePolicy::default())
            .expect("real P-256 TDX DCAP Quote v4 verifies");
        assert!(m.crypto_chain_verified);
        assert_eq!(m.raw_evidence.as_deref(), Some(quote.as_slice()));

        // Forward PCCS ordering [Root, Intermediate, PCK Leaf] must also verify.
        let fwd_pem_chain = format!("{root_pem}{int_pem}{pck_pem}");
        let mut fwd_qecd = Vec::new();
        fwd_qecd.extend_from_slice(&qe_report);
        fwd_qecd.extend_from_slice(qe_sig.as_ref());
        fwd_qecd.extend_from_slice(&(qe_auth_data.len() as u16).to_le_bytes());
        fwd_qecd.extend_from_slice(qe_auth_data);
        fwd_qecd.extend_from_slice(&5u16.to_le_bytes());
        fwd_qecd.extend_from_slice(&(fwd_pem_chain.len() as u32).to_le_bytes());
        fwd_qecd.extend_from_slice(fwd_pem_chain.as_bytes());
        let mut fwd_sig_data = Vec::new();
        fwd_sig_data.extend_from_slice(q_sig.as_ref());
        fwd_sig_data.extend_from_slice(ak_xy);
        fwd_sig_data.extend_from_slice(&6u16.to_le_bytes());
        fwd_sig_data.extend_from_slice(&(fwd_qecd.len() as u32).to_le_bytes());
        fwd_sig_data.extend_from_slice(&fwd_qecd);
        let mut fwd_quote = quote[..TDX_SIGNED_PREFIX_LEN].to_vec();
        fwd_quote.extend_from_slice(&(fwd_sig_data.len() as u32).to_le_bytes());
        fwd_quote.extend_from_slice(&fwd_sig_data);
        let fwd_m = provider
            .verify_evidence(&fwd_quote, &TeeEvidencePolicy::default())
            .expect("forward [Root, Intermediate, Leaf] PEM chain verifies");
        assert!(fwd_m.crypto_chain_verified);

        // Tampering 1 byte inside TD10 MRTD fails closed.
        let mut bad_body = quote.clone();
        bad_body[48 + 140] ^= 0x01;
        assert!(
            provider
                .verify_evidence(&bad_body, &TeeEvidencePolicy::default())
                .is_err()
        );

        // Tampering qe_auth_data breaks QE report_data binding and fails closed.
        let mut bad_auth = quote;
        let auth_pos = TDX_SIGNED_PREFIX_LEN + 4 + 134 + QE_REPORT_LEN + 64 + 2;
        bad_auth[auth_pos] ^= 0xFF;
        assert!(
            provider
                .verify_evidence(&bad_auth, &TeeEvidencePolicy::default())
                .is_err()
        );
    }

    #[test]
    fn amd_sev_snp_chain_verifier_validates_real_rsa4096_pss_ark_ask_vcek_and_rejects_forgery() {
        let ark_der = include_bytes!("amd_test_fixtures/ark.der").to_vec();
        let ask_der = include_bytes!("amd_test_fixtures/ask.der").to_vec();
        let vcek_der = include_bytes!("amd_test_fixtures/vcek.der").to_vec();
        let vcek_pkcs8 = include_bytes!("amd_test_fixtures/vcek_pkcs8.der");
        let fake_ask_leaf = include_bytes!("amd_test_fixtures/fake_ask_leaf.der");
        let fake_vcek_from_leaf = include_bytes!("amd_test_fixtures/fake_vcek_from_leaf.der");

        let rng = SystemRandom::new();
        let vcek_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, vcek_pkcs8, &rng)
                .expect("vcek p384 pkcs8");

        let mut report = vec![0u8; SEV_SNP_REPORT_LEN];
        report[0..4].copy_from_slice(&2u32.to_le_bytes()); // version 2
        report[4..8].copy_from_slice(&7u32.to_le_bytes()); // guest_svn 7
        report[52..56].copy_from_slice(&1u32.to_le_bytes()); // ECDSA P-384
        report[80..144].fill(0x5A); // report_data
        report[144..192].fill(0xCC); // measurement

        let sig = vcek_signer.sign(&rng, &report[0..672]).expect("sign snp");
        let sig_be = sig.as_ref();
        assert_eq!(sig_be.len(), 96);
        for i in 0..48 {
            report[672 + i] = sig_be[47 - i];
            report[744 + i] = sig_be[95 - i];
        }

        let provider = AmdSevSnpProvider::new().with_chain_verifier(std::sync::Arc::new(
            AmdSevSnpChainVerifier::new(ark_der.clone(), ask_der.clone(), vcek_der.clone()),
        ));
        let m = provider
            .verify_evidence(&report, &TeeEvidencePolicy::default())
            .expect("real RSA-4096 PSS SHA-384 ARK->ASK->VCEK(P-384) chain verifies");
        assert!(m.crypto_chain_verified);

        // Non-zero upper padding byte in r must fail closed (anti-malleability).
        let mut padded = report.clone();
        padded[672 + 50] = 0x01;
        assert!(
            provider
                .verify_evidence(&padded, &TeeEvidencePolicy::default())
                .is_err()
        );

        // Flipping 1 byte inside signed report body must fail closed.
        let mut tampered = report;
        tampered[150] ^= 0x01;
        assert!(
            provider
                .verify_evidence(&tampered, &TeeEvidencePolicy::default())
                .is_err()
        );

        // End-entity leaf (cA=FALSE) impersonating ASK must fail closed even when signed by pinned ARK.
        assert!(
            verify_amd_sev_snp_chain_pinned_at(
                &ark_der,
                fake_ask_leaf,
                fake_vcek_from_leaf,
                1_767_225_600,
            )
            .is_err()
        );

        // P-384 ARK/ASK/VCEK chain must be rejected by AMD SEV-SNP RSA-4096 PSS verifier.
        let (p384_ark, p384_ask, p384_vcek, _) = make_p384_chain();
        assert!(
            verify_amd_sev_snp_chain_pinned_at(&p384_ark, &p384_ask, &p384_vcek, 1_767_225_600)
                .is_err()
        );

        // Validity window enforcement rejects timestamps before notBefore (2025-01-01) and after notAfter (2099-01-01).
        assert!(
            verify_amd_sev_snp_chain_pinned_at(&ark_der, &ask_der, &vcek_der, 1_700_000_000)
                .is_err()
        );
        assert!(
            verify_amd_sev_snp_chain_pinned_at(&ark_der, &ask_der, &vcek_der, 4_200_000_000)
                .is_err()
        );
    }

    #[test]
    fn ec_chain_enforces_basic_constraints_path_len_key_usage_and_validity() {
        let mut root_params = CertificateParams::new(vec!["Root CA".into()]);
        root_params.alg = &PKCS_ECDSA_P384_SHA384;
        root_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let root_cert = Certificate::from_params(root_params).unwrap();
        let root_der = root_cert.serialize_der().unwrap();

        // Leaf masquerading as intermediate CA (cA=FALSE) must be rejected.
        let mut fake_int_params = CertificateParams::new(vec!["Fake Int".into()]);
        fake_int_params.alg = &PKCS_ECDSA_P384_SHA384;
        fake_int_params.is_ca = IsCa::NoCa;
        fake_int_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let fake_int_cert = Certificate::from_params(fake_int_params).unwrap();
        let fake_int_der = fake_int_cert.serialize_der_with_signer(&root_cert).unwrap();

        let mut leaf_params = CertificateParams::new(vec!["Forged Leaf".into()]);
        leaf_params.alg = &PKCS_ECDSA_P384_SHA384;
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let leaf_cert = Certificate::from_params(leaf_params).unwrap();
        let leaf_from_fake_der = leaf_cert.serialize_der_with_signer(&fake_int_cert).unwrap();

        assert!(
            verify_p384_chain_pinned(&root_der, &[&root_der, &fake_int_der], &leaf_from_fake_der)
                .is_err()
        );

        // Real CA intermediate under pathLenConstraint=0 root must also be rejected.
        let mut real_int_params = CertificateParams::new(vec!["Real Int".into()]);
        real_int_params.alg = &PKCS_ECDSA_P384_SHA384;
        real_int_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        real_int_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let real_int_cert = Certificate::from_params(real_int_params).unwrap();
        let real_int_der = real_int_cert.serialize_der_with_signer(&root_cert).unwrap();
        let leaf_from_real_int = leaf_cert.serialize_der_with_signer(&real_int_cert).unwrap();
        assert!(
            verify_p384_chain_pinned(&root_der, &[&root_der, &real_int_der], &leaf_from_real_int)
                .is_err()
        );

        // CA missing KeyUsage::KeyCertSign must be rejected.
        let mut no_ku_root_params = CertificateParams::new(vec!["NoKU Root".into()]);
        no_ku_root_params.alg = &PKCS_ECDSA_P384_SHA384;
        no_ku_root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        no_ku_root_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let no_ku_root = Certificate::from_params(no_ku_root_params).unwrap();
        let no_ku_root_der = no_ku_root.serialize_der().unwrap();
        let leaf_under_no_ku = leaf_cert.serialize_der_with_signer(&no_ku_root).unwrap();
        assert!(
            verify_p384_chain_pinned(&no_ku_root_der, &[&no_ku_root_der], &leaf_under_no_ku)
                .is_err()
        );

        // Byte-pinned Root CA omitting KeyUsage entirely is accepted per RFC 5280 trust anchor rules.
        let mut omitted_ku_root_params = CertificateParams::new(vec!["OmittedKU Root".into()]);
        omitted_ku_root_params.alg = &PKCS_ECDSA_P384_SHA384;
        omitted_ku_root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        omitted_ku_root_params.key_usages = vec![];
        let omitted_ku_root = Certificate::from_params(omitted_ku_root_params).unwrap();
        let omitted_ku_root_der = omitted_ku_root.serialize_der().unwrap();
        let leaf_under_omitted_ku_root = leaf_cert
            .serialize_der_with_signer(&omitted_ku_root)
            .unwrap();
        assert!(
            verify_p384_chain_pinned(
                &omitted_ku_root_der,
                &[&omitted_ku_root_der],
                &leaf_under_omitted_ku_root,
            )
            .is_ok()
        );

        // Intermediate CA omitting KeyUsage must still be rejected.
        let mut omitted_ku_int_params = CertificateParams::new(vec!["OmittedKU Int".into()]);
        omitted_ku_int_params.alg = &PKCS_ECDSA_P384_SHA384;
        omitted_ku_int_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        omitted_ku_int_params.key_usages = vec![];
        let omitted_ku_int = Certificate::from_params(omitted_ku_int_params).unwrap();
        let omitted_ku_int_der = omitted_ku_int
            .serialize_der_with_signer(&omitted_ku_root)
            .unwrap();
        let leaf_under_omitted_ku_int = leaf_cert
            .serialize_der_with_signer(&omitted_ku_int)
            .unwrap();
        assert!(
            verify_p384_chain_pinned(
                &omitted_ku_root_der,
                &[&omitted_ku_root_der, &omitted_ku_int_der],
                &leaf_under_omitted_ku_int,
            )
            .is_err()
        );

        // Direct leaf signed by valid root (pathLen=0 allows 0 intermediate CAs) succeeds.
        let direct_leaf = leaf_cert.serialize_der_with_signer(&root_cert).unwrap();
        assert!(verify_p384_chain_pinned(&root_der, &[&root_der], &direct_leaf).is_ok());

        // Issuer != parent.Subject must be rejected (leaf signed by other root with same key check fails).
        let (other_root_der, _, other_leaf_der, _) = make_p384_chain();
        assert!(verify_p384_chain_pinned(&root_der, &[&root_der], &other_leaf_der).is_err());
        assert!(
            verify_p384_chain_pinned(&other_root_der, &[&other_root_der], &direct_leaf).is_err()
        );
    }
}
