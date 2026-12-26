#![allow(unsafe_code)]
use super::CryptoLib;
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::native::helpers::parse_bool_arg;

use blst::{
    BLST_ERROR, blst_fp, blst_fp12, blst_p1, blst_p1_affine, blst_p2, blst_p2_affine, blst_scalar,
};

use crate::application_engine::ApplicationEngine;
use crate::application_engine::native_interop::{Bls12381Group, Bls12381Interop, Bls12381Kind};
use neo_protocol::Hardfork;
/// BLS12-381 scalar field modulus `r` in 32-byte little-endian representation.
const BLS12_381_SCALAR_MODULUS_LE: [u8; 32] = [
    0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0x02, 0xa4, 0xbd, 0x53,
    0x05, 0xd8, 0xa1, 0x09, 0x08, 0xd8, 0x39, 0x33, 0x48, 0x7d, 0x9d, 0x29, 0x53, 0xa7, 0xed, 0x73,
];

fn validate_and_negate_bls_scalar(scalar: &[u8], neg: bool) -> Result<[u8; 32]> {
    if scalar.len() != 32 {
        return Err(Error::native_contract(
            "Invalid BLS12-381 scalar size".to_string(),
        ));
    }
    let mut scalar_bytes = [0u8; 32];
    scalar_bytes.copy_from_slice(scalar);

    for i in (0..32).rev() {
        match scalar_bytes[i].cmp(&BLS12_381_SCALAR_MODULUS_LE[i]) {
            std::cmp::Ordering::Less => break,
            std::cmp::Ordering::Greater => {
                return Err(Error::native_contract(
                    "Invalid BLS12-381 scalar: out of field range".to_string(),
                ));
            }
            std::cmp::Ordering::Equal if i == 0 => {
                return Err(Error::native_contract(
                    "Invalid BLS12-381 scalar: out of field range".to_string(),
                ));
            }
            std::cmp::Ordering::Equal => {}
        }
    }

    if !neg || scalar_bytes == [0u8; 32] {
        return Ok(scalar_bytes);
    }

    let mut negated = [0u8; 32];
    let mut borrow: u16 = 0;
    for i in 0..32 {
        let lhs = u16::from(BLS12_381_SCALAR_MODULUS_LE[i]);
        let rhs = u16::from(scalar_bytes[i]) + borrow;
        if lhs >= rhs {
            negated[i] = (lhs - rhs) as u8;
            borrow = 0;
        } else {
            negated[i] = (lhs + 256 - rhs) as u8;
            borrow = 1;
        }
    }
    Ok(negated)
}

impl CryptoLib {
    /// Zero-marshaling `StackItem` dispatch for BLS12-381 methods, downcasting
    /// `Bls12381Interop` handles directly and returning `StackItem::from_interface`
    /// without intermediate byte re-encoding.
    pub(super) fn try_invoke_bls12381_stack_items(
        &self,
        engine: &ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
    ) -> Option<Result<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "bls12381Equal" if args.len() == 2 => {
                let x = args[0].as_interface::<Bls12381Interop>().ok()?;
                let y = args[1].as_interface::<Bls12381Interop>().ok()?;
                if x.kind() != y.kind() {
                    return Some(Err(Error::native_contract(
                        "BLS12-381 type mismatch".to_string(),
                    )));
                }
                Some(Ok(StackItem::Boolean(x.bytes() == y.bytes())))
            }
            "bls12381Add" if args.len() == 2 => {
                let x = args[0].as_interface::<Bls12381Interop>().ok()?;
                let y = args[1].as_interface::<Bls12381Interop>().ok()?;
                Some((|| {
                    if x.kind().group() != y.kind().group() {
                        return Err(Error::native_contract(
                            "BLS12-381 type mismatch".to_string(),
                        ));
                    }
                    let (output_kind, bytes) = match x.kind().group() {
                        Bls12381Group::G1 => {
                            let p1 = self.deserialize_g1(x.bytes())?;
                            let p2 = self.deserialize_g1(y.bytes())?;
                            let result = self.g1_add(&p1, &p2);
                            (Bls12381Kind::G1Projective, self.serialize_g1(&result)?)
                        }
                        Bls12381Group::G2 => {
                            let p1 = self.deserialize_g2(x.bytes())?;
                            let p2 = self.deserialize_g2(y.bytes())?;
                            let result = self.g2_add(&p1, &p2);
                            (Bls12381Kind::G2Projective, self.serialize_g2(&result)?)
                        }
                        Bls12381Group::Gt => {
                            let p1 = self.deserialize_gt(x.bytes())?;
                            let p2 = self.deserialize_gt(y.bytes())?;
                            let result = self.gt_add(&p1, &p2);
                            (Bls12381Kind::Gt, self.serialize_gt(&result)?)
                        }
                    };
                    Ok(StackItem::from_interface(Bls12381Interop::new(
                        output_kind,
                        bytes,
                    )?))
                })())
            }
            "bls12381Mul" if args.len() == 2 || args.len() == 3 => {
                let point = args[0].as_interface::<Bls12381Interop>().ok()?;
                let StackItem::ByteString(scalar) = &args[1] else {
                    return None;
                };
                let neg = if args.len() == 3 {
                    match &args[2] {
                        StackItem::Boolean(b) => *b,
                        _ => return None,
                    }
                } else {
                    false
                };
                Some((|| {
                    let scalar_bytes = validate_and_negate_bls_scalar(scalar, neg)?;
                    let (output_kind, bytes) = match point.kind().group() {
                        Bls12381Group::G1 => {
                            let p = self.deserialize_g1(point.bytes())?;
                            let result = self.g1_mul(&p, &scalar_bytes, false);
                            (Bls12381Kind::G1Projective, self.serialize_g1(&result)?)
                        }
                        Bls12381Group::G2 => {
                            let p = self.deserialize_g2(point.bytes())?;
                            let result = self.g2_mul(&p, &scalar_bytes, false);
                            (Bls12381Kind::G2Projective, self.serialize_g2(&result)?)
                        }
                        Bls12381Group::Gt => {
                            let p = self.deserialize_gt(point.bytes())?;
                            let result = self.gt_mul(&p, &scalar_bytes, false);
                            (Bls12381Kind::Gt, self.serialize_gt(&result)?)
                        }
                    };
                    Ok(StackItem::from_interface(Bls12381Interop::new(
                        output_kind,
                        bytes,
                    )?))
                })())
            }
            "bls12381Pairing" if args.len() == 2 => {
                let g1_point = args[0].as_interface::<Bls12381Interop>().ok()?;
                let g2_point = args[1].as_interface::<Bls12381Interop>().ok()?;
                Some((|| {
                    if g1_point.kind().group() != Bls12381Group::G1
                        || g2_point.kind().group() != Bls12381Group::G2
                    {
                        return Err(Error::native_contract(
                            "BLS12-381 type mismatch".to_string(),
                        ));
                    }
                    let p1 = self.deserialize_g1(g1_point.bytes())?;
                    let p2 = self.deserialize_g2(g2_point.bytes())?;
                    let bytes = self.compute_pairing(&p1, &p2)?;
                    Ok(StackItem::from_interface(Bls12381Interop::new(
                        Bls12381Kind::Gt,
                        bytes,
                    )?))
                })())
            }
            "bls12381Serialize" if args.len() == 1 => {
                let interop = args[0].as_interface::<Bls12381Interop>().ok()?;
                Some((|| {
                    let data = interop.bytes();
                    let bytes = match interop.kind().group() {
                        Bls12381Group::G1 => {
                            let point = self.deserialize_g1(data)?;
                            let mut proj = blst_p1::default();
                            // SAFETY: `point` is a validated G1 affine point from `deserialize_g1`.
                            unsafe {
                                blst::blst_p1_from_affine(&mut proj, &point);
                            }
                            self.serialize_g1(&proj)?
                        }
                        Bls12381Group::G2 => {
                            let point = self.deserialize_g2(data)?;
                            let mut proj = blst_p2::default();
                            // SAFETY: `point` is a validated G2 affine point from `deserialize_g2`.
                            unsafe {
                                blst::blst_p2_from_affine(&mut proj, &point);
                            }
                            self.serialize_g2(&proj)?
                        }
                        Bls12381Group::Gt => {
                            let point = self.deserialize_gt(data)?;
                            self.serialize_gt(&point)?
                        }
                    };
                    Ok(StackItem::from_byte_string(bytes))
                })())
            }
            "bls12381Deserialize" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                Some((|| {
                    let (kind, bytes) = match data.len() {
                        48 => {
                            let _ = self.deserialize_g1(data)?;
                            (Bls12381Kind::G1Affine, data.clone())
                        }
                        96 => {
                            if Self::is_compressed_infinity(data)
                                && !engine.is_hardfork_enabled(Hardfork::HfIara)
                            {
                                return Err(Error::native_contract("Invalid G2 point"));
                            }
                            let _ = self.deserialize_g2(data)?;
                            (Bls12381Kind::G2Affine, data.clone())
                        }
                        576 => {
                            let _ = self.deserialize_gt(data)?;
                            (Bls12381Kind::Gt, data.clone())
                        }
                        _ => {
                            return Err(Error::native_contract(
                                "Invalid BLS12-381 serialized point size".to_string(),
                            ));
                        }
                    };
                    Ok(StackItem::from_interface(Bls12381Interop::new(
                        kind,
                        bytes.into_vec(),
                    )?))
                })())
            }
            _ => None,
        }
    }

    /// BLS12-381 point addition
    pub(super) fn bls12381_add(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "bls12381Add requires two point arguments".to_string(),
            ));
        }

        let x = Bls12381Interop::from_encoded_bytes(&args[0])?;
        let y = Bls12381Interop::from_encoded_bytes(&args[1])?;

        if x.kind().group() != y.kind().group() {
            return Err(Error::native_contract(
                "BLS12-381 type mismatch".to_string(),
            ));
        }

        let bytes = match x.kind().group() {
            Bls12381Group::G1 => {
                let p1 = self.deserialize_g1(x.bytes())?;
                let p2 = self.deserialize_g1(y.bytes())?;
                let result = self.g1_add(&p1, &p2);
                self.serialize_g1(&result)?
            }
            Bls12381Group::G2 => {
                let p1 = self.deserialize_g2(x.bytes())?;
                let p2 = self.deserialize_g2(y.bytes())?;
                let result = self.g2_add(&p1, &p2);
                self.serialize_g2(&result)?
            }
            Bls12381Group::Gt => {
                let p1 = self.deserialize_gt(x.bytes())?;
                let p2 = self.deserialize_gt(y.bytes())?;
                let result = self.gt_add(&p1, &p2);
                self.serialize_gt(&result)?
            }
        };

        let output_kind = match x.kind().group() {
            Bls12381Group::G1 => Bls12381Kind::G1Projective,
            Bls12381Group::G2 => Bls12381Kind::G2Projective,
            Bls12381Group::Gt => Bls12381Kind::Gt,
        };
        Ok(Bls12381Interop::new(output_kind, bytes)?.to_encoded_bytes())
    }

    /// BLS12-381 equality check
    pub(super) fn bls12381_equal(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "bls12381Equal requires two point arguments".to_string(),
            ));
        }

        let x = Bls12381Interop::from_encoded_bytes(&args[0])?;
        let y = Bls12381Interop::from_encoded_bytes(&args[1])?;

        if x.kind() != y.kind() {
            return Err(Error::native_contract(
                "BLS12-381 type mismatch".to_string(),
            ));
        }

        // Validated Bls12381Interop payloads carry canonical compressed G1/G2
        // or canonical Fp12 byte encodings of matching kind, so equality is O(1).
        Ok(vec![u8::from(x.bytes() == y.bytes())])
    }

    /// BLS12-381 scalar multiplication
    pub(super) fn bls12381_mul(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "bls12381Mul requires point and scalar arguments".to_string(),
            ));
        }

        let point = Bls12381Interop::from_encoded_bytes(&args[0])?;
        let scalar = &args[1];
        // Neo converts Boolean arguments through StackItem truthiness, so any
        // non-zero integer value (e.g. Integer(256) encoded as [0x00, 0x01]) is true.
        let neg = args.get(2).is_some_and(|arg| parse_bool_arg(arg));

        let scalar_bytes = validate_and_negate_bls_scalar(scalar, neg)?;

        let bytes = match point.kind().group() {
            Bls12381Group::G1 => {
                let p = self.deserialize_g1(point.bytes())?;
                let result = self.g1_mul(&p, &scalar_bytes, false);
                self.serialize_g1(&result)?
            }
            Bls12381Group::G2 => {
                let p = self.deserialize_g2(point.bytes())?;
                let result = self.g2_mul(&p, &scalar_bytes, false);
                self.serialize_g2(&result)?
            }
            Bls12381Group::Gt => {
                let p = self.deserialize_gt(point.bytes())?;
                let result = self.gt_mul(&p, &scalar_bytes, false);
                self.serialize_gt(&result)?
            }
        };

        let output_kind = match point.kind().group() {
            Bls12381Group::G1 => Bls12381Kind::G1Projective,
            Bls12381Group::G2 => Bls12381Kind::G2Projective,
            Bls12381Group::Gt => Bls12381Kind::Gt,
        };
        Ok(Bls12381Interop::new(output_kind, bytes)?.to_encoded_bytes())
    }

    /// BLS12-381 pairing operation
    pub(super) fn bls12381_pairing(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "bls12381Pairing requires G1 and G2 point arguments".to_string(),
            ));
        }

        let g1_point = Bls12381Interop::from_encoded_bytes(&args[0])?;
        let g2_point = Bls12381Interop::from_encoded_bytes(&args[1])?;

        if g1_point.kind().group() != Bls12381Group::G1
            || g2_point.kind().group() != Bls12381Group::G2
        {
            return Err(Error::native_contract(
                "BLS12-381 type mismatch".to_string(),
            ));
        }

        let p1 = self.deserialize_g1(g1_point.bytes())?;
        let p2 = self.deserialize_g2(g2_point.bytes())?;

        let bytes = self.compute_pairing(&p1, &p2)?;
        Ok(Bls12381Interop::new(Bls12381Kind::Gt, bytes)?.to_encoded_bytes())
    }

    /// BLS12-381 point serialization
    pub(super) fn bls12381_serialize(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "bls12381Serialize requires point argument".to_string(),
            ));
        }
        let interop = Bls12381Interop::from_encoded_bytes(&args[0])?;
        let data = interop.bytes();
        match interop.kind().group() {
            Bls12381Group::G1 => {
                let point = self.deserialize_g1(data)?;
                let mut proj = blst_p1::default();
                // SAFETY: `point` is a validated G1 affine point from `deserialize_g1`.
                unsafe {
                    blst::blst_p1_from_affine(&mut proj, &point);
                }
                self.serialize_g1(&proj)
            }
            Bls12381Group::G2 => {
                let point = self.deserialize_g2(data)?;
                let mut proj = blst_p2::default();
                // SAFETY: `point` is a validated G2 affine point from `deserialize_g2`.
                unsafe {
                    blst::blst_p2_from_affine(&mut proj, &point);
                }
                self.serialize_g2(&proj)
            }
            Bls12381Group::Gt => {
                let point = self.deserialize_gt(data)?;
                self.serialize_gt(&point)
            }
        }
    }

    /// BLS12-381 point deserialization
    ///
    /// C# v3.11.2 passes the `ApplicationEngine` here so the canonical
    /// compressed G2 identity can be special-cased from HF_Iara onwards.
    pub(super) fn bls12381_deserialize(
        &self,
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "bls12381Deserialize requires bytes argument".to_string(),
            ));
        }

        let data = &args[0];

        let (kind, bytes) = match data.len() {
            48 => {
                let _ = self.deserialize_g1(data)?;
                (Bls12381Kind::G1Affine, data.clone())
            }
            96 => {
                // C# v3.11.2: the canonical compressed G2 identity
                // (`0xc0 || 0x00…`) maps to `G2Affine.Identity` only from
                // HF_Iara onwards. Before Iara, `G2Affine.FromCompressed`
                // faults on it: decompression computes `y = sqrt(x^3 + B)`
                // before the infinity select, and `4(1+i)` is not a square
                // in Fp2, so `Fp2.Sqrt` throws for `x == 0`.
                if Self::is_compressed_infinity(data)
                    && !engine.is_hardfork_enabled(Hardfork::HfIara)
                {
                    return Err(Error::native_contract("Invalid G2 point"));
                }
                let _ = self.deserialize_g2(data)?;
                (Bls12381Kind::G2Affine, data.clone())
            }
            576 => {
                let _ = self.deserialize_gt(data)?;
                (Bls12381Kind::Gt, data.clone())
            }
            _ => {
                return Err(Error::native_contract(
                    "Invalid BLS12-381 serialized point size".to_string(),
                ));
            }
        };

        Ok(Bls12381Interop::new(kind, bytes)?.to_encoded_bytes())
    }

    // BLS12-381 helper functions
    //
    // SAFETY NOTES for all BLS12-381 FFI calls:
    // - The blst library is a well-audited cryptographic library used in Ethereum 2.0
    // - All pointer arguments are valid: we pass references to stack-allocated or heap-allocated
    //   Rust values that outlive the FFI call
    // - Output buffers are pre-allocated with correct sizes (48 bytes for G1, 96 bytes for G2,
    //   576 bytes for Fp12)
    // - The blst library handles invalid curve points gracefully by returning error codes
    //   rather than causing undefined behavior

    /// Detects the compressed encoding of the point at infinity.
    ///
    /// C# `G1Affine`/`G2Affine.FromBytes` accept it:
    /// `_checked = (!infinity_flag_set | (infinity_flag_set & !sort_flag_set & x.IsZero))
    ///              & compression_flag_set`
    /// i.e. only `0xC0 || 0x00…` is a valid compressed infinity. `blst` rejects that
    /// encoding outright, so it must be handled before handing the bytes to blst.
    fn is_compressed_infinity(data: &[u8]) -> bool {
        data.first() == Some(&0xC0) && data[1..].iter().all(|&b| b == 0)
    }

    fn deserialize_g1(&self, data: &[u8]) -> Result<blst_p1_affine> {
        if data.len() < 48 {
            return Err(Error::native_contract("G1 point must be at least 48 bytes"));
        }
        let mut point = blst_p1_affine::default();
        // SAFETY: `point` is a valid mutable reference, `data.as_ptr()` points to valid memory
        // for at least 48 bytes (checked above). blst returns an error code for invalid input
        // rather than causing UB.
        unsafe {
            if Self::is_compressed_infinity(data) {
                // blst represents the affine point at infinity as `x == y == 0`,
                // which is exactly `blst_p1_affine::default()`.
                return Ok(point);
            }
            let result = blst::blst_p1_uncompress(&mut point, data.as_ptr());
            if result != BLST_ERROR::BLST_SUCCESS {
                return Err(Error::native_contract("Invalid G1 point"));
            }
            if !blst::blst_p1_affine_in_g1(&point) {
                return Err(Error::native_contract(
                    "G1 point not in correct subgroup".to_string(),
                ));
            }
        }
        Ok(point)
    }

    fn deserialize_g2(&self, data: &[u8]) -> Result<blst_p2_affine> {
        if data.len() < 96 {
            return Err(Error::native_contract("G2 point must be at least 96 bytes"));
        }
        let mut point = blst_p2_affine::default();
        // SAFETY: `point` is a valid mutable reference, `data.as_ptr()` points to valid memory
        // for at least 96 bytes (checked above). blst returns an error code for invalid input
        // rather than causing UB.
        unsafe {
            if Self::is_compressed_infinity(data) {
                return Ok(point);
            }
            let result = blst::blst_p2_uncompress(&mut point, data.as_ptr());
            if result != BLST_ERROR::BLST_SUCCESS {
                return Err(Error::native_contract("Invalid G2 point"));
            }
            if !blst::blst_p2_affine_in_g2(&point) {
                return Err(Error::native_contract(
                    "G2 point not in correct subgroup".to_string(),
                ));
            }
        }
        Ok(point)
    }

    fn serialize_g1(&self, point: &blst_p1) -> Result<Vec<u8>> {
        let mut out = vec![0u8; 48];
        // SAFETY: `out` is pre-allocated with exactly 48 bytes (G1 compressed size),
        // `point` is a valid reference to a blst_p1 structure.
        unsafe {
            blst::blst_p1_compress(out.as_mut_ptr(), point);
        }
        Ok(out)
    }

    fn serialize_g2(&self, point: &blst_p2) -> Result<Vec<u8>> {
        let mut out = vec![0u8; 96];
        // SAFETY: `out` is pre-allocated with exactly 96 bytes (G2 compressed size),
        // `point` is a valid reference to a blst_p2 structure.
        unsafe {
            blst::blst_p2_compress(out.as_mut_ptr(), point);
        }
        Ok(out)
    }

    fn serialize_gt(&self, point: &blst_fp12) -> Result<Vec<u8>> {
        const FP_SIZE: usize = 48;
        const FP2_SIZE: usize = FP_SIZE * 2;
        const FP6_SIZE: usize = FP2_SIZE * 3;
        const FP12_SIZE: usize = FP6_SIZE * 2;

        let mut out = vec![0u8; FP12_SIZE];
        let mut offset = 0usize;

        for fp6_index in [1usize, 0usize] {
            for fp2_index in [2usize, 1usize, 0usize] {
                for fp_index in [1usize, 0usize] {
                    let fp = &point.fp6[fp6_index].fp2[fp2_index].fp[fp_index];
                    // SAFETY: `out` slice is pre-sized to 48 bytes for each field element.
                    unsafe {
                        blst::blst_bendian_from_fp(out[offset..offset + FP_SIZE].as_mut_ptr(), fp);
                    }
                    offset += FP_SIZE;
                }
            }
        }

        Ok(out)
    }

    fn g1_add(&self, p1: &blst_p1_affine, p2: &blst_p1_affine) -> blst_p1 {
        let mut result = blst_p1::default();
        let mut p1_proj = blst_p1::default();
        let mut p2_proj = blst_p1::default();
        // SAFETY: All arguments are valid references to properly initialized blst structures.
        // The blst library performs curve point addition without UB for any valid input.
        unsafe {
            blst::blst_p1_from_affine(&mut p1_proj, p1);
            blst::blst_p1_from_affine(&mut p2_proj, p2);
            blst::blst_p1_add(&mut result, &p1_proj, &p2_proj);
        }
        result
    }

    fn g2_add(&self, p1: &blst_p2_affine, p2: &blst_p2_affine) -> blst_p2 {
        let mut result = blst_p2::default();
        let mut p1_proj = blst_p2::default();
        let mut p2_proj = blst_p2::default();
        // SAFETY: All arguments are valid references to properly initialized blst structures.
        // The blst library performs curve point addition without UB for any valid input.
        unsafe {
            blst::blst_p2_from_affine(&mut p1_proj, p1);
            blst::blst_p2_from_affine(&mut p2_proj, p2);
            blst::blst_p2_add(&mut result, &p1_proj, &p2_proj);
        }
        result
    }

    fn gt_add(&self, p1: &blst_fp12, p2: &blst_fp12) -> blst_fp12 {
        let mut result = blst_fp12::default();
        // SAFETY: All arguments are valid references to properly initialized blst structures.
        // GT group operation corresponds to multiplication in Fp12.
        unsafe {
            blst::blst_fp12_mul(&mut result, p1, p2);
        }
        result
    }

    fn g1_mul(&self, p: &blst_p1_affine, scalar: &[u8; 32], neg: bool) -> blst_p1 {
        let mut result = blst_p1::default();
        let mut p_proj = blst_p1::default();
        let mut scalar_val = blst_scalar::default();

        // SAFETY: All arguments are valid references. `scalar` is exactly 32 bytes as required
        // by blst_scalar_from_lendian. The blst library handles scalar multiplication safely.
        unsafe {
            blst::blst_p1_from_affine(&mut p_proj, p);
            blst::blst_scalar_from_lendian(&mut scalar_val, scalar.as_ptr());

            // blst_p1_mult expects a projective point
            blst::blst_p1_mult(&mut result, &p_proj, scalar_val.b.as_ptr(), 256);

            // Handle negation by negating the result
            if neg {
                blst::blst_p1_cneg(&mut result, true);
            }
        }
        result
    }

    fn g2_mul(&self, p: &blst_p2_affine, scalar: &[u8; 32], neg: bool) -> blst_p2 {
        let mut result = blst_p2::default();
        let mut p_proj = blst_p2::default();
        let mut scalar_val = blst_scalar::default();

        // SAFETY: All arguments are valid references. `scalar` is exactly 32 bytes as required
        // by blst_scalar_from_lendian. The blst library handles scalar multiplication safely.
        unsafe {
            blst::blst_p2_from_affine(&mut p_proj, p);
            blst::blst_scalar_from_lendian(&mut scalar_val, scalar.as_ptr());

            blst::blst_p2_mult(&mut result, &p_proj, scalar_val.b.as_ptr(), 256);

            if neg {
                blst::blst_p2_cneg(&mut result, true);
            }
        }
        result
    }

    fn gt_mul(&self, p: &blst_fp12, scalar: &[u8; 32], neg: bool) -> blst_fp12 {
        // SAFETY: `blst_fp12_one` returns a pointer to a static constant (the identity element).
        let mut result = unsafe { *blst::blst_fp12_one() };
        let base = *p;

        for byte in scalar.iter().rev() {
            for bit in (0..8).rev() {
                let mut next = blst_fp12::default();
                // SAFETY: `next` and `result` are distinct valid `blst_fp12` locals,
                // avoiding simultaneous `&mut` and `&` aliasing into FFI.
                unsafe {
                    blst::blst_fp12_sqr(&mut next, &result);
                }
                result = next;
                if (byte >> bit) & 1 == 1 {
                    let mut prod = blst_fp12::default();
                    // SAFETY: `prod`, `result`, and `base` are distinct valid `blst_fp12` locals.
                    unsafe {
                        blst::blst_fp12_mul(&mut prod, &result, &base);
                    }
                    result = prod;
                }
            }
        }

        if neg {
            // SAFETY: result is a valid blst_fp12 value. C# Gt negation conjugates Fp12.
            unsafe {
                blst::blst_fp12_conjugate(&mut result);
            }
        }

        result
    }

    fn deserialize_gt(&self, data: &[u8]) -> Result<blst_fp12> {
        const FP_SIZE: usize = 48;
        const FP2_SIZE: usize = FP_SIZE * 2;
        const FP6_SIZE: usize = FP2_SIZE * 3;
        const FP12_SIZE: usize = FP6_SIZE * 2;

        if data.len() != FP12_SIZE {
            return Err(Error::native_contract(
                "Invalid BLS12-381 GT point size".to_string(),
            ));
        }

        let mut point = blst_fp12::default();
        let mut offset = 0usize;

        for fp6_index in [1usize, 0usize] {
            for fp2_index in [2usize, 1usize, 0usize] {
                for fp_index in [1usize, 0usize] {
                    let slice = &data[offset..offset + FP_SIZE];
                    Self::read_fp_from_bendian(
                        &mut point.fp6[fp6_index].fp2[fp2_index].fp[fp_index],
                        slice,
                    )?;
                    offset += FP_SIZE;
                }
            }
        }

        Ok(point)
    }

    fn read_fp_from_bendian(target: &mut blst_fp, data: &[u8]) -> Result<()> {
        const FP_SIZE: usize = 48;
        if data.len() != FP_SIZE {
            return Err(Error::native_contract(
                "Invalid BLS12-381 field element size".to_string(),
            ));
        }

        // SAFETY: `data` length is validated to be exactly 48 bytes (FP_SIZE) above.
        // `target` is a valid mutable reference to a blst_fp struct.
        unsafe {
            blst::blst_fp_from_bendian(target, data.as_ptr());
        }

        let mut check = [0u8; FP_SIZE];
        // SAFETY: `target` was just written by `blst_fp_from_bendian`. `check` is a
        // stack-allocated 48-byte array matching the expected output size.
        unsafe {
            blst::blst_bendian_from_fp(check.as_mut_ptr(), target);
        }

        if check != data {
            return Err(Error::native_contract(
                "Invalid BLS12-381 GT point".to_string(),
            ));
        }

        Ok(())
    }

    fn compute_pairing(&self, g1: &blst_p1_affine, g2: &blst_p2_affine) -> Result<Vec<u8>> {
        let mut miller = blst_fp12::default();
        let mut result = blst_fp12::default();
        // SAFETY: All arguments are distinct valid references to properly initialized
        // blst structures, avoiding simultaneous `&mut`/`&` aliasing in `blst_final_exp`.
        unsafe {
            blst::blst_miller_loop(&mut miller, g2, g1);
            blst::blst_final_exp(&mut result, &miller);
        }
        self.serialize_gt(&result)
    }
}

#[cfg(test)]
mod tests {
    use super::CryptoLib;

    #[test]
    fn bls12381_mul_validates_scalar_range_and_negates_mod_r() {
        let crypto = CryptoLib::new();
        // Construct canonical non-subgroup Fp12(2): real scalar 2 in FP12 (all upper components 0).
        let mut raw = [0u8; 576];
        raw[575] = 2;
        let gt_interop =
            super::Bls12381Interop::new(super::Bls12381Kind::Gt, raw.to_vec()).unwrap();
        let gt_arg = gt_interop.to_encoded_bytes();

        // Scalar == r and scalar > r must fail.
        assert!(
            crypto
                .bls12381_mul(&[gt_arg.clone(), super::BLS12_381_SCALAR_MODULUS_LE.to_vec()])
                .is_err()
        );
        let mut above_r = super::BLS12_381_SCALAR_MODULUS_LE;
        above_r[0] += 1;
        assert!(
            crypto
                .bls12381_mul(&[gt_arg.clone(), above_r.to_vec()])
                .is_err()
        );

        // Negating scalar 1 yields (r - 1), matching C# `p ^ (-Scalar.One)` on non-subgroup Fp12(2).
        let mut one = [0u8; 32];
        one[0] = 1;
        let mut r_minus_one = super::BLS12_381_SCALAR_MODULUS_LE;
        r_minus_one[0] -= 1;
        let res_neg = crypto
            .bls12381_mul(&[gt_arg.clone(), one.to_vec(), vec![1]])
            .unwrap();
        let res_r_minus_1 = crypto
            .bls12381_mul(&[gt_arg, r_minus_one.to_vec(), vec![0]])
            .unwrap();
        assert_eq!(res_neg, res_r_minus_1);
    }

    #[test]
    fn bls12381_compressed_infinity_requires_zero_x_bits() {
        let crypto = CryptoLib::new();
        let mut g1_valid = vec![0u8; 48];
        g1_valid[0] = 0xC0;
        assert!(crypto.deserialize_g1(&g1_valid).is_ok());

        let mut g2_valid = vec![0u8; 96];
        g2_valid[0] = 0xC0;
        assert!(crypto.deserialize_g2(&g2_valid).is_ok());

        for bad_tag in [0xC1u8, 0xDFu8] {
            let mut g1_bad = vec![0u8; 48];
            g1_bad[0] = bad_tag;
            assert!(
                crypto.deserialize_g1(&g1_bad).is_err(),
                "G1 malformed infinity 0x{bad_tag:02x} must fail"
            );

            let mut g2_bad = vec![0u8; 96];
            g2_bad[0] = bad_tag;
            assert!(
                crypto.deserialize_g2(&g2_bad).is_err(),
                "G2 malformed infinity 0x{bad_tag:02x} must fail"
            );
        }
    }

    #[test]
    fn phase2c_bls12381_equal_uses_canonical_byte_equality() {
        let crypto = CryptoLib::new();
        let mut g1_inf = vec![0u8; 48];
        g1_inf[0] = 0xC0;
        let a = super::Bls12381Interop::new(super::Bls12381Kind::G1Affine, g1_inf.clone())
            .unwrap()
            .to_encoded_bytes();
        let b = super::Bls12381Interop::new(super::Bls12381Kind::G1Affine, g1_inf)
            .unwrap()
            .to_encoded_bytes();
        assert_eq!(crypto.bls12381_equal(&[a.clone(), b]).unwrap(), vec![1]);

        let mut g2_inf = vec![0u8; 96];
        g2_inf[0] = 0xC0;
        let g2 = super::Bls12381Interop::new(super::Bls12381Kind::G2Affine, g2_inf)
            .unwrap()
            .to_encoded_bytes();
        assert!(crypto.bls12381_equal(&[a, g2]).is_err());
    }
}
