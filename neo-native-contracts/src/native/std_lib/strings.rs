use super::StdLib;
use crate::native::helpers::parse_bool_arg;
use neo_protocol::Hardfork;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::CoreError as Error;
use neo_smart_contract::error::CoreResult as Result;
use neo_vm::BinarySerializer;
use neo_vm::StackItem;
use unicode_segmentation::UnicodeSegmentation;

impl StdLib {
    /// Splits a string by a delimiter.
    /// Supports 2 overloads:
    /// - stringSplit(str, separator) -> splits string, keeps empty entries
    /// - stringSplit(str, separator, removeEmptyEntries) -> splits with option to remove empty entries
    pub(super) fn string_split(
        &self,
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "stringSplit requires at least 2 arguments (str, separator)".to_string(),
            ));
        }

        // Neo's 1024-byte input cap applies to the string being split only;
        // enforce length limit before UTF-8/slice allocations.
        self.ensure_max_input_len(&args[0], "stringSplit")?;

        let string_data = std::str::from_utf8(&args[0])
            .map_err(|_| Error::native_contract("Invalid UTF-8 string"))?;

        let separator = std::str::from_utf8(&args[1])
            .map_err(|_| Error::native_contract("Invalid UTF-8 separator"))?;

        // Parse optional removeEmptyEntries parameter (default: false).
        // Neo converts Boolean arguments through StackItem truthiness, so any
        // non-zero integer value (e.g. Integer(256) encoded as [0x00, 0x01]) is true.
        let remove_empty_entries = args.get(2).is_some_and(|arg| parse_bool_arg(arg));

        // Split the string
        let parts: Vec<&str> = if separator.is_empty() {
            // .NET String.Split with an empty separator returns the input as a
            // single element instead of splitting between every character the
            // way Rust's `split("")` does.
            if remove_empty_entries && string_data.is_empty() {
                Vec::new()
            } else {
                vec![string_data]
            }
        } else if remove_empty_entries {
            string_data
                .split(separator)
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            string_data.split(separator).collect()
        };

        let items = parts
            .into_iter()
            .map(|part| StackItem::from_byte_string(part.as_bytes().to_vec()))
            .collect::<Vec<_>>();
        let array_item = StackItem::from_array(items);
        BinarySerializer::serialize(&array_item, engine.execution_limits())
            .map_err(|e| Error::native_contract(format!("stringSplit failed: {e}")))
    }

    /// Gets the length of a string.
    ///
    /// C# v3.11.2 `StrLen` returns the number of Unicode codepoints
    /// (`str.EnumerateRunes().Count()`) since `HF_Huyao` — a value that no
    /// longer depends on the Unicode tables or the platform — and the number
    /// of grapheme clusters (C# `TextElementEnumerator`) before it. For
    /// example: "🦆" = 1 on both paths, while decomposed "ã" (a + combining
    /// tilde) is 1 grapheme but 2 codepoints.
    pub(super) fn str_len(&self, engine: &ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "strLen requires string argument".to_string(),
            ));
        }

        self.ensure_max_input_len(&args[0], "strLen")?;

        let string_data = std::str::from_utf8(&args[0])
            .map_err(|_| Error::native_contract("Invalid UTF-8 string"))?;

        // Since HF_Huyao count Unicode scalar values (C# runes); before HF_Huyao,
        // match C# `StringInfo.GetTextElementEnumerator`, which splits UAX #29
        // Unicode 15.1+ GB9c Indic conjunct sequences (`InCB=Linker`).
        let length = if engine.is_hardfork_enabled(Hardfork::HfHuyao) {
            string_data.chars().count() as i32
        } else {
            count_pre_huyao_text_elements(string_data) as i32
        };
        Ok(length.to_le_bytes().to_vec())
    }
}

/// UAX #29 `InCB=Linker` Virama characters joined by `unicode-segmentation` 1.14's GB9c rule.
#[inline]
fn is_incb_linker(c: char) -> bool {
    matches!(
        c,
        '\u{094D}'
            | '\u{09CD}'
            | '\u{0ACD}'
            | '\u{0B4D}'
            | '\u{0C4D}'
            | '\u{0D4D}'
            | '\u{1039}'
            | '\u{17D2}'
            | '\u{1A60}'
            | '\u{1B44}'
            | '\u{1BAB}'
            | '\u{A9C0}'
            | '\u{AAF6}'
            | '\u{10A3F}'
            | '\u{11133}'
            | '\u{113D0}'
            | '\u{1193E}'
            | '\u{11A3A}'
            | '\u{11A47}'
            | '\u{11A99}'
            | '\u{11F42}'
    )
}

/// Sorted inclusive UAX #29 `InCB=Consonant` ranges used by `unicode-segmentation` 1.14's GB9c rule.
const INCB_CONSONANT_RANGES: &[(char, char)] = &[
    ('\u{0915}', '\u{0939}'),
    ('\u{0958}', '\u{095F}'),
    ('\u{0978}', '\u{097F}'),
    ('\u{0995}', '\u{09A8}'),
    ('\u{09AA}', '\u{09B0}'),
    ('\u{09B2}', '\u{09B2}'),
    ('\u{09B6}', '\u{09B9}'),
    ('\u{09DC}', '\u{09DD}'),
    ('\u{09DF}', '\u{09DF}'),
    ('\u{09F0}', '\u{09F1}'),
    ('\u{0A95}', '\u{0AA8}'),
    ('\u{0AAA}', '\u{0AB0}'),
    ('\u{0AB2}', '\u{0AB3}'),
    ('\u{0AB5}', '\u{0AB9}'),
    ('\u{0AF9}', '\u{0AF9}'),
    ('\u{0B15}', '\u{0B28}'),
    ('\u{0B2A}', '\u{0B30}'),
    ('\u{0B32}', '\u{0B33}'),
    ('\u{0B35}', '\u{0B39}'),
    ('\u{0B5C}', '\u{0B5D}'),
    ('\u{0B5F}', '\u{0B5F}'),
    ('\u{0B71}', '\u{0B71}'),
    ('\u{0C15}', '\u{0C28}'),
    ('\u{0C2A}', '\u{0C39}'),
    ('\u{0C58}', '\u{0C5A}'),
    ('\u{0D15}', '\u{0D3A}'),
    ('\u{1000}', '\u{102A}'),
    ('\u{103F}', '\u{103F}'),
    ('\u{1050}', '\u{1055}'),
    ('\u{105A}', '\u{105D}'),
    ('\u{1061}', '\u{1061}'),
    ('\u{1065}', '\u{1066}'),
    ('\u{106E}', '\u{1070}'),
    ('\u{1075}', '\u{1081}'),
    ('\u{108E}', '\u{108E}'),
    ('\u{1780}', '\u{17B3}'),
    ('\u{1A20}', '\u{1A54}'),
    ('\u{1B0B}', '\u{1B0C}'),
    ('\u{1B13}', '\u{1B33}'),
    ('\u{1B45}', '\u{1B4C}'),
    ('\u{1B83}', '\u{1BA0}'),
    ('\u{1BAE}', '\u{1BAF}'),
    ('\u{1BBB}', '\u{1BBD}'),
    ('\u{A989}', '\u{A98B}'),
    ('\u{A98F}', '\u{A9B2}'),
    ('\u{A9E0}', '\u{A9E4}'),
    ('\u{A9E7}', '\u{A9EF}'),
    ('\u{A9FA}', '\u{A9FE}'),
    ('\u{AA60}', '\u{AA6F}'),
    ('\u{AA71}', '\u{AA73}'),
    ('\u{AA7A}', '\u{AA7A}'),
    ('\u{AA7E}', '\u{AA7F}'),
    ('\u{AAE0}', '\u{AAEA}'),
    ('\u{ABC0}', '\u{ABDA}'),
    ('\u{10A00}', '\u{10A00}'),
    ('\u{10A10}', '\u{10A13}'),
    ('\u{10A15}', '\u{10A17}'),
    ('\u{10A19}', '\u{10A35}'),
    ('\u{11103}', '\u{11126}'),
    ('\u{11144}', '\u{11144}'),
    ('\u{11147}', '\u{11147}'),
    ('\u{11380}', '\u{11389}'),
    ('\u{1138B}', '\u{1138B}'),
    ('\u{1138E}', '\u{1138E}'),
    ('\u{11390}', '\u{113B5}'),
    ('\u{11900}', '\u{11906}'),
    ('\u{11909}', '\u{11909}'),
    ('\u{1190C}', '\u{11913}'),
    ('\u{11915}', '\u{11916}'),
    ('\u{11918}', '\u{1192F}'),
    ('\u{11A00}', '\u{11A00}'),
    ('\u{11A0B}', '\u{11A32}'),
    ('\u{11A50}', '\u{11A50}'),
    ('\u{11A5C}', '\u{11A83}'),
    ('\u{11B0A}', '\u{11B0A}'),
    ('\u{11DF1}', '\u{11DF1}'),
    ('\u{11F04}', '\u{11F10}'),
    ('\u{11F12}', '\u{11F33}'),
];

#[inline]
fn is_incb_consonant(c: char) -> bool {
    INCB_CONSONANT_RANGES
        .binary_search_by(|&(start, end)| {
            if c < start {
                std::cmp::Ordering::Greater
            } else if c > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Counts text elements matching pre-`HF_Huyao` C# `StringInfo.GetTextElementEnumerator`.
///
/// `unicode-segmentation` applies UAX #29 Unicode 15.1+ GB9c (joining `InCB=Consonant`
/// sequences across `InCB=Linker`), whereas .NET's `StringInfo` splits after each
/// `InCB=Linker` before a trailing `InCB=Consonant`. Splitting those GB9c joins preserves
/// pre-Huyao consensus parity.
pub(super) fn count_pre_huyao_text_elements(s: &str) -> usize {
    let mut count = 0usize;
    for cluster in s.graphemes(true) {
        let mut chars = cluster.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        count += 1;
        let mut saw_linker = matches!(first, '\u{1CF5}' | '\u{1CF6}');
        for ch in chars {
            if matches!(ch, '\u{1CF5}' | '\u{1CF6}') {
                // Unicode 15+ reclassified Vedic Jihvamuliya/Upadhmaniya as InCB=Linker;
                // .NET StringInfo breaks both before it and before any trailing consonant.
                count += 1;
                saw_linker = true;
            } else if is_incb_linker(ch) {
                saw_linker = true;
            } else if saw_linker && is_incb_consonant(ch) {
                count += 1;
                saw_linker = false;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::count_pre_huyao_text_elements;

    #[test]
    fn pre_huyao_text_elements_match_dotnet_stringinfo_on_gb9c_and_clusters() {
        assert_eq!(count_pre_huyao_text_elements("\u{0915}\u{094d}\u{0937}"), 2);
        assert_eq!(
            count_pre_huyao_text_elements("\u{0915}\u{094d}\u{200d}\u{0937}"),
            2
        );
        assert_eq!(
            count_pre_huyao_text_elements("\u{0915}\u{094d}\u{0937}\u{094d}\u{092e}"),
            3
        );
        assert_eq!(count_pre_huyao_text_elements("\u{0915}\u{094d}\u{0902}"), 1);
        assert_eq!(count_pre_huyao_text_elements("\u{0995}\u{09cd}\u{09b7}"), 2);
        assert_eq!(count_pre_huyao_text_elements("\u{0a95}\u{0acd}\u{0ab7}"), 2);
        assert_eq!(count_pre_huyao_text_elements("\u{0b15}\u{0b4d}\u{0b37}"), 2);
        assert_eq!(count_pre_huyao_text_elements("\u{0c15}\u{0c4d}\u{0c37}"), 2);
        assert_eq!(count_pre_huyao_text_elements("\u{0d15}\u{0d4d}\u{0d37}"), 2);
        assert_eq!(count_pre_huyao_text_elements("\r\n"), 1);
        assert_eq!(
            count_pre_huyao_text_elements("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"),
            1
        );
        assert_eq!(count_pre_huyao_text_elements("\u{1100}\u{1161}\u{11a8}"), 1);
        assert_eq!(count_pre_huyao_text_elements("\u{1f1fa}\u{1f1f8}"), 1);
        assert_eq!(count_pre_huyao_text_elements("\u{0915}\u{1cf5}\u{0915}"), 3);
        assert_eq!(count_pre_huyao_text_elements("\u{0915}\u{1cf6}\u{0915}"), 3);
    }
}
