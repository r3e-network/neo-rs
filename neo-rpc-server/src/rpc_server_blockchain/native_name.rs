//! Invariant name matching for the three read-only ContractNameOrHashOrId RPCs.
use neo_primitives::UInt160;
use std::sync::LazyLock;

pub(super) fn lookup(name: &str) -> Option<UInt160> {
    // Only the fixed names/hashes are shared. Deployment and activation still
    // come from the current snapshot. Never retain a ContractManagement instance.
    type NativeName = (Box<str>, UInt160);
    static NAMES: LazyLock<Box<[NativeName]>> = LazyLock::new(|| {
        neo_execution::native::composition::standard_registry()
            .contracts()
            .map(|contract| (contract.name().into(), contract.hash()))
            .collect()
    });
    let find = |text: &str| {
        NAMES
            .iter()
            .find_map(|(stored, hash)| stored.eq_ignore_ascii_case(text).then_some(*hash))
    };
    if let Some(hash) = find(name) {
        return Some(hash);
    }

    // Only the name comparison ignores these characters. Never feed the folded
    // text back to the hash or ID parser. Bound scratch even for long inputs.
    let max = NAMES.iter().map(|(key, _)| key.len()).max()?;
    let mut folded = String::with_capacity(max);
    for ch in name.chars() {
        let ch = match ch {
            ch if ch.is_ascii_graphic() => ch,
            '\u{212a}' => 'k',
            _ if ignored(ch) => continue,
            _ => return None,
        };
        if folded.len() == max {
            return None;
        }
        folded.push(ch);
    }
    find(&folded)
}

// Neo v3.11.6 ToScriptHash uses InvariantCultureIgnoreCase. To regenerate,
// compare each Unicode scalar to "" with .NET 10.0.16 InvariantCulture.CompareInfo
// (CompareOptions.IgnoreCase, FullVersion 31129), then merge consecutive matches.
// Of the non-ASCII scalars with an ASCII lowercase letter, only Kelvin sign
// compares equal to that letter. This is not a general-purpose Unicode fold.
fn ignored(c: char) -> bool {
    matches!(u32::from(c),
        0x0000..=0x0008
        | 0x000E..=0x001F
        | 0x007F..=0x0084
        | 0x0086..=0x009F
        | 0x00AD
        | 0x034F
        | 0x0488..=0x0489
        | 0x0591..=0x05AF
        | 0x05BD
        | 0x05C4..=0x05C5
        | 0x0600..=0x0605
        | 0x0610..=0x061A
        | 0x061C
        | 0x0640
        | 0x06D6..=0x06DD
        | 0x06DF..=0x06E4
        | 0x06E7..=0x06E8
        | 0x06EA..=0x06ED
        | 0x070F
        | 0x0740
        | 0x0743..=0x0744
        | 0x0747..=0x074A
        | 0x07FA
        | 0x0890..=0x0891
        | 0x0898..=0x089D
        | 0x08CA..=0x08E2
        | 0x08EA..=0x08EF
        | 0x08F3
        | 0x0951..=0x0952
        | 0x0F18..=0x0F19
        | 0x0F35
        | 0x0F37
        | 0x0F3E..=0x0F3F
        | 0x0F86..=0x0F87
        | 0x0FC6
        | 0x17B4..=0x17B5
        | 0x17D3
        | 0x180A..=0x180F
        | 0x1A7F
        | 0x1B6B..=0x1B73
        | 0x1CD0..=0x1CE8
        | 0x1CF4
        | 0x1CF7..=0x1CF9
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x2064
        | 0x2066..=0x206F
        | 0x2D7F
        | 0xA670..=0xA672
        | 0xA8E0..=0xA8F1
        | 0xFE00..=0xFE0F
        | 0xFE21
        | 0xFE23..=0xFE26
        | 0xFE28
        | 0xFE2A..=0xFE2D
        | 0xFE2F
        | 0xFE73
        | 0xFEFF
        | 0xFFF9..=0xFFFB
        | 0x102E0
        | 0x10EFD..=0x10EFF
        | 0x110BD
        | 0x110CD
        | 0x11366..=0x1136C
        | 0x11370..=0x11374
        | 0x13430..=0x13440
        | 0x13447..=0x13455
        | 0x16FE4
        | 0x1BCA0..=0x1BCA3
        | 0x1CF00..=0x1CF2D
        | 0x1CF30..=0x1CF46
        | 0x1D165..=0x1D169
        | 0x1D16D..=0x1D182
        | 0x1D185..=0x1D18B
        | 0x1D1AA..=0x1D1AD
        | 0x1D242..=0x1D244
        | 0x1DA00..=0x1DA36
        | 0x1DA3B..=0x1DA6C
        | 0x1DA75
        | 0x1DA84
        | 0x1DA9B..=0x1DA9F
        | 0x1DAA1..=0x1DAAF
        | 0x1E8D0..=0x1E8D6
        | 0xE0001
        | 0xE0020..=0xE007F
        | 0xE0100..=0xE01EF
    )
}
