//! BIP-39 mnemonic derivation and entropy round-trip integration tests.

use neo_cryptography::Hex;
use neo_wallets::{get_mnemonic_code, get_mnemonic_code_with_language, mnemonic_to_entropy};

#[test]
fn entropy_too_short_throws() {
    let entropy = vec![0u8; 15];
    assert!(get_mnemonic_code(&entropy).is_err());
}

#[test]
fn entropy_not_multiple_of_4_throws() {
    let entropy = vec![0u8; 17];
    assert!(get_mnemonic_code(&entropy).is_err());
}

#[test]
fn entropy_too_long_throws() {
    let entropy = vec![0u8; 33];
    assert!(get_mnemonic_code(&entropy).is_err());
}

#[test]
fn test_vectors() {
    let cases = vec![
        (
            "00000000000000000000000000000000",
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        ),
        (
            "7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f",
            "legal winner thank year wave sausage worth useful legal winner thank yellow",
        ),
        (
            "80808080808080808080808080808080",
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage above",
        ),
        (
            "ffffffffffffffffffffffffffffffff",
            "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong",
        ),
        (
            "000000000000000000000000000000000000000000000000",
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon agent",
        ),
        (
            "7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f",
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal will",
        ),
        (
            "808080808080808080808080808080808080808080808080",
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter always",
        ),
        (
            "ffffffffffffffffffffffffffffffffffffffffffffffff",
            "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo when",
        ),
        (
            "0000000000000000000000000000000000000000000000000000000000000000",
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art",
        ),
        (
            "7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f",
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title",
        ),
        (
            "8080808080808080808080808080808080808080808080808080808080808080",
            "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless",
        ),
        (
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo vote",
        ),
        (
            "9e885d952ad362caeb4efe34a8e91bd2",
            "ozone drill grab fiber curtain grace pudding thank cruise elder eight picnic",
        ),
        (
            "6610b25967cdcca9d59875f5cb50b0ea75433311869e930b",
            "gravity machine north sort system female filter attitude volume fold club stay feature office ecology stable narrow fog",
        ),
        (
            "68a79eaca2324873eacc50cb9c6eca8cc68ea5d936f98787c60c7ebc74e6ce7c",
            "hamster diagram private dutch cause delay private meat slide toddler razor book happy fancy gospel tennis maple dilemma loan word shrug inflict delay length",
        ),
        (
            "c0ba5a8e914111210f2bd131f3d5e08d",
            "scheme spot photo card baby mountain device kick cradle pact join borrow",
        ),
        (
            "6d9be1ee6ebd27a258115aad99b7317b9c8d28b6d76431c3",
            "horn tenant knee talent sponsor spell gate clip pulse soap slush warm silver nephew swap uncle crack brave",
        ),
        (
            "9f6a2878b2520799a44ef18bc7df394e7061a224d2c33cd015b157d746869863",
            "panda eyebrow bullet gorilla call smoke muffin taste mesh discover soft ostrich alcohol speed nation flash devote level hobby quick inner drive ghost inside",
        ),
        (
            "23db8160a31d3e0dca3688ed941adbf3",
            "cat swing flag economy stadium alone churn speed unique patch report train",
        ),
        (
            "8197a4a47f0425faeaa69deebc05ca29c0a5b5cc76ceacc0",
            "light rule cinnamon wrap drastic word pride squirrel upgrade then income fatal apart sustain crack supply proud access",
        ),
        (
            "066dca1a2bb7e8a1db2832148ce9933eea0f3ac9548d793112d9a95c9407efad",
            "all hour make first leader extend hole alien behind guard gospel lava path output census museum junior mass reopen famous sing advance salt reform",
        ),
        (
            "f30f8c1da665478f49b001d94c5fc452",
            "vessel ladder alter error federal sibling chat ability sun glass valve picture",
        ),
        (
            "c10ec20dc3cd9f652c7fac2f1230f7a3c828389a14392f05",
            "scissors invite lock maple supreme raw rapid void congress muscle digital elegant little brisk hair mango congress clump",
        ),
        (
            "f585c11aec520db57dd353c69554b21a89b20fb0650966fa0a9d6f74fd989d8f",
            "void come effort suffer camp survey warrior heavy shoot primary clutch crush open amazing screen patrol group space point ten exist slush involve unfold",
        ),
    ];

    for (entropy_hex, expected_mnemonic) in cases {
        let entropy = Hex::try_decode(entropy_hex).unwrap();
        let mnemonic = get_mnemonic_code_with_language(&entropy, "en")
            .unwrap()
            .join(" ");
        assert_eq!(mnemonic, expected_mnemonic);
        let words: Vec<&str> = mnemonic.split(' ').collect();
        let decoded = mnemonic_to_entropy(&words).unwrap();
        assert_eq!(*decoded, entropy);
    }
}

#[test]
fn language_fallbacks_to_parent_or_english() {
    let entropy: Vec<u8> = (0..16).map(|i| (i * 3 + 7) as u8).collect();
    let en = get_mnemonic_code_with_language(&entropy, "en").unwrap();
    let en_us = get_mnemonic_code_with_language(&entropy, "en-US").unwrap();
    assert_eq!(en, en_us);

    let fallback = get_mnemonic_code_with_language(&entropy, "xx-YY").unwrap();
    assert_eq!(en, fallback);

    let pt = get_mnemonic_code_with_language(&entropy, "pt").unwrap();
    let pt_br = get_mnemonic_code_with_language(&entropy, "pt-BR").unwrap();
    assert_eq!(pt, pt_br);

    let zh = get_mnemonic_code_with_language(&entropy, "zh").unwrap();
    let zh_cn = get_mnemonic_code_with_language(&entropy, "zh-CN").unwrap();
    assert_eq!(zh, zh_cn);

    let zh_hant = get_mnemonic_code_with_language(&entropy, "zh-Hant").unwrap();
    let zh_hant_tw = get_mnemonic_code_with_language(&entropy, "zh-Hant-TW").unwrap();
    let zh_tw = get_mnemonic_code_with_language(&entropy, "zh-TW").unwrap();
    assert_eq!(zh_hant, zh_hant_tw);
    assert_eq!(zh_hant, zh_tw);
}

#[test]
fn supported_languages_roundtrip() {
    let entropy: Vec<u8> = (0..32).map(|i| (i * 7 + 11) as u8).collect();
    for language in ["cs", "es", "fr", "it", "ja", "ko", "pt", "zh", "zh-Hant"] {
        let mnemonic = get_mnemonic_code_with_language(&entropy, language).unwrap();
        let words: Vec<&str> = mnemonic.iter().map(String::as_str).collect();
        let decoded = mnemonic_to_entropy(&words).unwrap();
        assert_eq!(*decoded, entropy, "language {language}");
    }
}

#[test]
fn invalid_mnemonic_errors_remain_stable() {
    assert_eq!(
        mnemonic_to_entropy(&["abandon"; 11]).unwrap_err(),
        "The number of words should be 12, 15, 18, 21 or 24."
    );

    let invalid_word = vec!["not-a-bip39-word"; 12];
    assert_eq!(
        mnemonic_to_entropy(&invalid_word).unwrap_err(),
        "The word 'not-a-bip39-word' is not in the BIP-39 wordlist."
    );
    assert_eq!(
        mnemonic_to_entropy(&[""; 12]).unwrap_err(),
        "The word '' is not in the BIP-39 wordlist."
    );
    assert_eq!(
        mnemonic_to_entropy(&["abandon abandon"; 12]).unwrap_err(),
        "The word 'abandon abandon' is not in the BIP-39 wordlist."
    );
    assert_eq!(
        mnemonic_to_entropy(&[" abandon"; 12]).unwrap_err(),
        "The word ' abandon' is not in the BIP-39 wordlist."
    );

    let invalid_checksum = vec!["abandon"; 12];
    assert_eq!(
        mnemonic_to_entropy(&invalid_checksum).unwrap_err(),
        "Invalid mnemonic: checksum does not match."
    );
}
