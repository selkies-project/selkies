/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The dead keys a keyboard spells accented letters with, shared by every injector that
//! types a character its layout has no key for as a person on that layout would.

/// The dead keys a layout carries, each with the lower case letters it composes, every base
/// ahead of its accented letter, as X's Compose tables have them.
const DEAD_KEYS: [(u32, &str); 13] = [
    (0xFE50, "aàeèiìnǹoòuùwẁyỳ"),
    (0xFE51, "aácćeégǵiíkḱlĺmḿnńoópṕrŕsśuúwẃyýzź"),
    (0xFE52, "aâcĉeêgĝhĥiîjĵoôsŝuûwŵyŷzẑ"),
    (0xFE53, "aãeẽiĩnñoõuũvṽyỹ"),
    (0xFE54, "aāeēgḡiīoōuūyȳ"),
    (0xFE55, "aăeĕgğiĭoŏuŭ"),
    (0xFE56, "aȧbḃcċdḋeėfḟgġhḣmṁnṅoȯpṗrṙsṡtṫwẇxẋyẏzż"),
    (0xFE57, "aäeëhḧiïoötẗuüwẅxẍyÿ"),
    (0xFE58, "aåuůwẘyẙ"),
    (0xFE59, "oőuű"),
    (0xFE5A, "aǎcčdďeěgǧhȟiǐjǰkǩlľnňoǒrřsštťuǔzž"),
    (0xFE5B, "cçdḑeȩgģhḩkķlļnņrŗsştţ"),
    (0xFE5C, "aąeęiįoǫuų"),
];

/// The keys that spell `ch` through a dead key, as a keyboard of a layout without a key for it
/// types it: ê as `dead_circumflex` and `e`, ^ as `dead_circumflex` and the space bar. None
/// where `resolves` misses either key, or no dead key spells it.
pub fn dead_key_keysyms(ch: char, resolves: impl Fn(u32) -> bool) -> Option<[u32; 2]> {
    let keys = match ch {
        '`' => [0xFE50, 0x20],
        '^' => [0xFE52, 0x20],
        '~' => [0xFE53, 0x20],
        _ => {
            let mut lower = ch.to_lowercase();
            let (Some(letter), None) = (lower.next(), lower.next()) else {
                return None;
            };
            let (dead, base) = DEAD_KEYS.iter().find_map(|(dead, letters)| {
                let mut pairs = letters.chars();
                while let (Some(base), Some(accented)) = (pairs.next(), pairs.next()) {
                    if accented == letter {
                        return Some((*dead, base));
                    }
                }
                None
            })?;
            let base = if letter == ch {
                base
            } else {
                base.to_ascii_uppercase()
            };
            [dead, u32::from(base)]
        }
    };
    keys.iter().all(|k| resolves(*k)).then_some(keys)
}

/// The keys that spell the spacing accent `ch` (´ ¨ ¸ ¯ ˘ ˙ ° ˝ ˇ ˛): its dead key twice, as X's
/// Compose table has it. A browser on a layout with dead keys sends such an accent as the preview
/// of the dead key pressed, then a BackSpace, which takes the character before it where the accent
/// is not typed. None where `resolves` misses the dead key, or `ch` is no spacing accent.
pub(crate) fn spacing_accent_keysyms(ch: char, resolves: impl Fn(u32) -> bool) -> Option<[u32; 2]> {
    let dead = match ch {
        '´' => 0xFE51,
        '¨' => 0xFE57,
        '¸' => 0xFE5B,
        '¯' => 0xFE54,
        '˘' => 0xFE55,
        '˙' => 0xFE56,
        '°' => 0xFE58,
        '˝' => 0xFE59,
        'ˇ' => 0xFE5A,
        '˛' => 0xFE5C,
        _ => return None,
    };
    resolves(dead).then_some([dead, dead])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every accented letter of the table is its base and the dead key's mark, composed, and
    /// X's Compose file spells the spacing accents with the space bar.
    #[test]
    fn a_dead_key_spells_what_the_keymap_has_no_key_for() {
        let any = |_| true;
        assert_eq!(dead_key_keysyms('ê', any), Some([0xFE52, 0x65]));
        assert_eq!(dead_key_keysyms('Ê', any), Some([0xFE52, 0x45]));
        assert_eq!(dead_key_keysyms('~', any), Some([0xFE53, 0x20]));
        assert_eq!(dead_key_keysyms('ç', |k| k != 0xFE5B), None);
        assert_eq!(dead_key_keysyms('e', any), None);
        assert_eq!(dead_key_keysyms('漢', any), None);
        for (dead, letters) in DEAD_KEYS {
            let letters: Vec<char> = letters.chars().collect();
            for pair in letters.chunks(2) {
                let [base, accented] = pair else {
                    panic!("{dead:x}: a base without its letter");
                };
                assert!(
                    base.is_ascii_lowercase() && !accented.is_ascii(),
                    "{pair:?}"
                );
                assert_eq!(
                    dead_key_keysyms(*accented, any),
                    Some([dead, u32::from(*base)]),
                    "{pair:?}"
                );
            }
        }
    }

    /// A spacing accent is its dead key twice, and only where the layout has that dead key.
    #[test]
    fn a_spacing_accent_is_its_dead_key_twice() {
        let any = |_| true;
        assert_eq!(spacing_accent_keysyms('´', any), Some([0xFE51, 0xFE51]));
        assert_eq!(spacing_accent_keysyms('¨', any), Some([0xFE57, 0xFE57]));
        assert_eq!(spacing_accent_keysyms('¸', any), Some([0xFE5B, 0xFE5B]));
        assert_eq!(spacing_accent_keysyms('ˇ', any), Some([0xFE5A, 0xFE5A]));
        assert_eq!(spacing_accent_keysyms('°', any), Some([0xFE58, 0xFE58]));
        assert_eq!(spacing_accent_keysyms('´', |k| k != 0xFE51), None);
        assert_eq!(spacing_accent_keysyms('^', any), None);
        assert_eq!(dead_key_keysyms('´', any), None);
    }
}
