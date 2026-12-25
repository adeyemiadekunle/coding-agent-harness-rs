//! Which characters the names and the single-byte codes of fonts in PDF files stand for.

use unicode_normalization::UnicodeNormalization;

/// Names of one character each, in the order of the text after them.
const NAMES: [(&str, &str); 9] = [
    (
        "space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright \
         asterisk plus comma hyphen period slash zero one two three four five six seven eight nine \
         colon semicolon less equal greater question at bracketleft backslash bracketright \
         asciicircum underscore grave braceleft bar braceright asciitilde",
        " !\"#$%&'()*+,-./0123456789:;<=>?@[\\]^_`{|}~",
    ),
    (
        "exclamdown cent sterling currency yen brokenbar section dieresis copyright ordfeminine \
         guillemotleft logicalnot registered macron degree plusminus twosuperior threesuperior acute \
         mu paragraph periodcentered cedilla onesuperior ordmasculine guillemotright onequarter \
         onehalf threequarters questiondown AE Eth multiply Oslash Thorn germandbls ae eth divide \
         oslash thorn Dcroat dcroat Dslash dmacron Hbar hbar dotlessi IJ ij kgreenlandic Ldot ldot \
         Lslash lslash Eng eng OE oe Tbar tbar longs florin dotlessj",
        "¡¢£¤¥¦§¨©ª«¬®¯°±²³´µ¶·¸¹º»¼½¾¿ÆÐ×ØÞßæð÷øþĐđĐđĦħıĲĳĸĿŀŁłŊŋŒœŦŧſƒȷ",
    ),
    (
        "circumflex caron breve dotaccent ring ogonek tilde hungarumlaut endash emdash quoteleft \
         quoteright quotesinglbase quotedblleft quotedblright quotedblbase dagger daggerdbl bullet \
         ellipsis perthousand minute second guilsinglleft guilsinglright exclamdbl fraction \
         colonmonetary franc lira peseta Euro euro afii61289 numero trademark Ohm estimated \
         nonbreakingspace sfthyphen middot overscore figuredash horizontalbar underscoredbl",
        "ˆˇ˘˙˚˛˜˝–—‘’‚“”„†‡•…‰′″‹›‼⁄₡₣₤₧€€ℓ№™Ω℮\u{a0}\u{ad}·¯‒―‗",
    ),
    (
        "arrowleft arrowup arrowright arrowdown arrowboth arrowupdn arrowdblleft arrowdblup \
         arrowdblright arrowdbldown arrowdblboth universal partialdiff existential emptyset Delta \
         gradient element notelement suchthat product summation minus asteriskmath radical \
         proportional infinity angle logicaland logicalor intersection union integral therefore \
         similar congruent approxequal notequal equivalence lessequal greaterequal propersubset \
         propersuperset notsubset reflexsubset reflexsuperset circleplus circlemultiply \
         perpendicular dotmath lozenge aleph weierstrass Rfraktur Ifraktur carriagereturn \
         angleleft angleright",
        "←↑→↓↔↕⇐⇑⇒⇓⇔∀∂∃∅∆∇∈∉∋∏∑−∗√∝∞∠∧∨∩∪∫∴∼≅≈≠≡≤≥⊂⊃⊄⊆⊇⊕⊗⊥⋅◊ℵ℘ℜℑ↵〈〉",
    ),
    (
        "Alpha Beta Gamma Epsilon Zeta Eta Theta Iota Kappa Lambda Mu Nu Xi Omicron Pi Rho Sigma Tau \
         Upsilon Phi Chi Psi Omega alpha beta gamma delta epsilon zeta eta theta iota kappa lambda nu \
         xi omicron pi rho sigma1 sigma tau upsilon phi chi psi omega theta1 Upsilon1 phi1 omega1",
        "ΑΒΓΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩαβγδεζηθικλνξοπρςστυφχψωϑϒϕϖ",
    ),
    (
        "filledbox H22073 H18543 H18551 filledrect triagup triagrt triagdn triaglf circle H18533 \
         invbullet openbullet smileface invsmileface sun female male spade club heart diamond \
         musicalnote musicalnotedbl checkmark block ltshade shade dkshade",
        "■□▪▫▬▲►▼◄○●◘◦☺☻☼♀♂♠♣♥♦♪♫✓█░▒▓",
    ),
    (
        "zerosuperior foursuperior fivesuperior sixsuperior sevensuperior eightsuperior ninesuperior \
         nsuperior zeroinferior oneinferior twoinferior threeinferior fourinferior fiveinferior \
         sixinferior seveninferior eightinferior nineinferior onethird twothirds oneeighth \
         threeeighths fiveeighths seveneighths",
        "⁰⁴⁵⁶⁷⁸⁹ⁿ₀₁₂₃₄₅₆₇₈₉⅓⅔⅛⅜⅝⅞",
    ),
    // Those that only TeX has.
    (
        "angbracketleft angbracketright arrowbothv arrowdblbothv arrownortheast arrownorthwest \
         arrowsoutheast arrowsouthwest bardbl ceilingleft ceilingright circlecopyrt circledivide \
         circledot circleminus coproduct diamondmath equivasymptotic floorleft floorright follows \
         followsequal greatermuch lessmuch intersectionsq unionsq latticetop mapsto minusplus owner \
         precedes precedesequal prime similarequal subsetsqequal supersetsqequal triangle \
         triangleinv turnstileleft turnstileright unionmulti visiblespace wreathproduct",
        "⟨⟩↕⇕↗↖↘↙‖⌈⌉©⊘⊙⊖∐⋄≍⌊⌋≻≽≫≪⊓⊔⊤↦∓∋≺≼′≃⊑⊒△▽⊢⊣⊎␣≀",
    ),
    ("ff fi fl ffi ffl", "\u{fb00}\u{fb01}\u{fb02}\u{fb03}\u{fb04}"),
];

/// The ends of names such as `eacute`, and what they put on the letter.
const ACCENTS: [(&str, char); 14] = [
    ("grave", '\u{300}'),
    ("acute", '\u{301}'),
    ("circumflex", '\u{302}'),
    ("tilde", '\u{303}'),
    ("macron", '\u{304}'),
    ("breve", '\u{306}'),
    ("dotaccent", '\u{307}'),
    ("dieresis", '\u{308}'),
    ("ring", '\u{30a}'),
    ("hungarumlaut", '\u{30b}'),
    ("caron", '\u{30c}'),
    ("commaaccent", '\u{327}'),
    ("cedilla", '\u{327}'),
    ("ogonek", '\u{328}'),
];

/// The characters of a name such as `eacute`, `uni00E9` or `f_i.alt`.
pub(crate) fn named(name: &str) -> Option<String> {
    if name == ".notdef" {
        return Some(String::new());
    }
    let name = name.split('.').next()?;
    if name.contains('_') {
        return name.split('_').map(named).collect();
    }
    let known = || {
        let mut all = NAMES.iter().flat_map(|(names, chars)| {
            let names = names.split_whitespace();
            names.zip(chars.chars())
        });
        all.find(|(known, _)| *known == name).map(|(_, c)| c)
    };
    let hex = |digits: &str| {
        u32::from_str_radix(digits, 16)
            .ok()
            .and_then(char::from_u32)
    };
    let unicode = || {
        let four = name.strip_prefix("uni").filter(|digits| digits.len() == 4);
        let any = || {
            name.strip_prefix('u')
                .filter(|digits| (4..=6).contains(&digits.len()))
        };
        four.or_else(any).and_then(hex)
    };
    let mut letters = name.chars();
    let one = match (letters.next(), letters.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => Some(letter),
        _ => None,
    };
    let one = one
        .or_else(known)
        .or_else(unicode)
        .or_else(|| cyrillic_or_hebrew(name));
    one.or_else(|| accented(name)).map(String::from)
}

fn accented(name: &str) -> Option<char> {
    let (letter, accent) = name.split_at_checked(1)?;
    let letter = letter.chars().next().filter(char::is_ascii_alphabetic)?;
    let (_, accent) = ACCENTS.iter().find(|(end, _)| *end == accent)?;
    // There is one character for these, or no such name.
    let mut one = [letter, *accent].into_iter().nfc();
    one.next().filter(|_| one.next().is_none())
}

fn cyrillic_or_hebrew(name: &str) -> Option<char> {
    let number: u32 = name.strip_prefix("afii")?.parse().ok()?;
    let code = match number {
        10_023 => 0x401,
        10_017..=10_022 => 0x410 + number - 10_017,
        10_024..=10_049 => 0x416 + number - 10_024,
        10_071 => 0x451,
        10_065..=10_070 => 0x430 + number - 10_065,
        10_072..=10_097 => 0x436 + number - 10_072,
        57_664..=57_690 => 0x5d0 + number - 57_664,
        _ => return None,
    };
    char::from_u32(code)
}

/// The characters from 0xA1 on that Adobe's usual encoding has. `_` stands for none.
const STANDARD: &str = "¡¢£⁄¥ƒ§¤'“«‹›\u{fb01}\u{fb02}_–†‡·_¶•‚„”»…‰_¿_`´ˆ˜¯˘˙¨_˚¸_˝˛ˇ—\
                        ________________Æ_ª____ŁØŒº_____æ___ı__łøœß____";
/// From 0x80 to 0x9F.
const WINDOWS: &str = "€•‚ƒ„…†‡ˆ‰Š‹Œ•Ž••‘’“”•–—˜™š›œ•žŸ";
/// From 0x80 on.
const MAC: &str =
    "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø¿¡¬√ƒ≈∆«»…\u{a0}ÀÃÕŒœ\
                   –—“”‘’÷◊ÿŸ⁄¤‹›\u{fb01}\u{fb02}‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ_ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// The characters of the 256 codes of an encoding that PDF describes, or of the usual one.
pub(crate) fn encoding(name: &[u8]) -> Vec<Option<String>> {
    let mut all: Vec<Option<char>> = vec![None; 256];
    let mut set = |first: usize, chars: &str| {
        for (place, c) in all[first..].iter_mut().zip(chars.chars()) {
            *place = Some(c).filter(|c| *c != '_' || first == 32);
        }
    };
    let ascii: String = (' '..='~').collect();
    set(32, &ascii);
    match name {
        b"WinAnsiEncoding" => {
            set(0x80, WINDOWS);
            set(0xa0, &('\u{a0}'..='\u{ff}').collect::<String>());
        }
        b"MacRomanEncoding" => set(0x80, MAC),
        _ => {
            set(0xa1, STANDARD);
            set(0x27, "’");
            set(0x60, "‘");
        }
    }
    all.into_iter().map(|c| c.map(String::from)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_codes_have_their_characters() {
        for (names, chars) in NAMES {
            assert_eq!(
                names.split_whitespace().count(),
                chars.chars().count(),
                "{names}"
            );
        }
        for (name, text) in [
            ("A", "A"),
            ("eacute", "é"),
            ("Scommaaccent", "Ş"),
            ("uni20AC", "€"),
            ("u1F600", "😀"),
            ("f_f_i.alt", "ffi"),
            ("afii10065", "а"),
            (".notdef", ""),
        ] {
            assert_eq!(named(name).as_deref(), Some(text), "{name}");
        }
        for name in ["g12", "suppress", "qacute", "é", "", "uniZZZZ"] {
            assert_eq!(named(name), None, "{name}");
        }
        let code = |name: &str, code: usize| encoding(name.as_bytes())[code].clone();
        assert_eq!(code("StandardEncoding", 0xfb).as_deref(), Some("ß"));
        assert_eq!(code("StandardEncoding", 0x5f).as_deref(), Some("_"));
        assert_eq!(code("StandardEncoding", 0xb0), None);
        assert_eq!(code("WinAnsiEncoding", 0x80).as_deref(), Some("€"));
        assert_eq!(code("WinAnsiEncoding", 0xff).as_deref(), Some("ÿ"));
        assert_eq!(code("MacRomanEncoding", 0xff).as_deref(), Some("ˇ"));
    }
}
