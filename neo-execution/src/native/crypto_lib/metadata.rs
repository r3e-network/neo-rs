use super::CryptoLib;
use crate::native::method_macros::neo_native_contract_methods;

macro_rules! crypto_method_table {
    ([$($callback:tt)+]; $($args:tt)*) => {
        $($callback)+! {
            $($args)*
            ;
            {
                safe "recoverSecp256K1", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray], returns = ByteArray, active = HfEchidna, deprecated = HfHuyao, nullable = true, names = ["messageHash", "signature"] => engine recover_secp256k1;
                safe "recoverSecp256K1", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray], returns = ByteArray, active = HfHuyao, nullable = true, names = ["messageHash", "signature"] => engine recover_secp256k1;
                safe "sha256", fee = 1 << 15, flags = [], params = [ByteArray], returns = ByteArray, names = ["data"] => args sha256;
                safe "ripemd160", fee = 1 << 15, flags = [], params = [ByteArray], returns = ByteArray, names = ["data"] => args ripemd160;
                safe "murmur32", fee = 1 << 13, flags = [], params = [ByteArray, Integer], returns = ByteArray, names = ["data", "seed"] => args murmur32;
                safe "keccak256", fee = 1 << 15, flags = [], params = [ByteArray], returns = ByteArray, active = HfCockatrice, names = ["data"] => args keccak256;
                safe "verifyWithECDsa", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray, Integer], returns = Boolean, deprecated = HfCockatrice, names = ["message", "pubkey", "signature", "curve"] => engine verify_with_ecdsa;
                safe "verifyWithECDsa", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray, Integer], returns = Boolean, active = HfCockatrice, deprecated = HfGorgon, names = ["message", "pubkey", "signature", "curveHash"] => engine verify_with_ecdsa;
                safe "verifyWithECDsa", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray, Integer], returns = Boolean, active = HfGorgon, names = ["message", "pubkey", "signature", "curveHash"] => engine verify_with_ecdsa;
                safe "verifyWithEd25519", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray], returns = Boolean, active = HfEchidna, deprecated = HfGorgon, names = ["message", "pubkey", "signature"] => engine verify_with_ed25519;
                safe "verifyWithEd25519", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray], returns = Boolean, active = HfGorgon, names = ["message", "pubkey", "signature"] => engine verify_with_ed25519;
                safe "bls12381Add", fee = 1 << 19, flags = [], params = [InteropInterface, InteropInterface], returns = InteropInterface, names = ["x", "y"] => args bls12381_add;
                safe "bls12381Equal", fee = 1 << 5, flags = [], params = [InteropInterface, InteropInterface], returns = Boolean, names = ["x", "y"] => args bls12381_equal;
                safe "bls12381Mul", fee = 1 << 21, flags = [], params = [InteropInterface, ByteArray, Boolean], returns = InteropInterface, names = ["x", "mul", "neg"] => args bls12381_mul;
                safe "bls12381Pairing", fee = 1 << 23, flags = [], params = [InteropInterface, InteropInterface], returns = InteropInterface, names = ["g1", "g2"] => args bls12381_pairing;
                safe "bls12381Serialize", fee = 1 << 19, flags = [], params = [InteropInterface], returns = ByteArray, names = ["g"] => args bls12381_serialize;
                safe "bls12381Deserialize", fee = 1 << 19, flags = [], params = [ByteArray], returns = InteropInterface, names = ["data"] => engine bls12381_deserialize;
                safe "verifyWithFalconPadded1024", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray], returns = Boolean, active = HfIara, names = ["message", "pubkey", "signature"] => args verify_with_falcon_padded_1024;
                safe "verifyWithSQIsignI", fee = 1 << 21, flags = [], params = [ByteArray, ByteArray, ByteArray], returns = Boolean, active = HfIara, names = ["message", "pubkey", "signature"] => args verify_with_sqisign_i;
                safe "verifyWithUovIsPkc", fee = 1 << 15, flags = [], params = [ByteArray, ByteArray, ByteArray], returns = Boolean, active = HfIara, names = ["message", "pubkey", "signature"] => args verify_with_uov_is_pkc;
            }
        }
    };

    ($callback:ident; $($args:tt)*) => {
        crypto_method_table!([$callback]; $($args)*)
    };
}

neo_native_contract_methods!(
    CryptoLib,
    table = crypto_method_table,
    aliases = [],
    unknown = |method| crate::error::CoreError::native_contract(format!(
        "Unknown CryptoLib method: {method}"
    ))
);
