//! FTS3/FTS4 tokenizers: `simple`, `porter` and `unicode61`.
//!
//! Tokens carry byte offsets into the original UTF-8 text so `offsets()` and
//! `snippet()` can report and highlight exact slices.

/// One token produced by a tokenizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    /// Normalized term text.
    pub text: String,
    /// Start byte offset in the original text.
    pub start: usize,
    /// End byte offset in the original text.
    pub end: usize,
}

/// Which tokenizer an FTS table uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tokenizer {
    /// ASCII alphanumeric runs; every byte >= 0x80 is a token character.
    Simple,
    /// `simple` followed by the Porter stemmer.
    Porter,
    /// Unicode61 with diacritic removal configured by `remove_diacritics`.
    Unicode61 {
        /// 0 strips nothing, 1/2 strip Latin diacritics.
        remove_diacritics: u8,
    },
}

impl Tokenizer {
    /// Tokenizes `input`, returning normalized terms and byte offsets.
    pub(crate) fn tokenize(&self, input: &str) -> Vec<Token> {
        match self {
            Self::Simple => simple_tokens(input),
            Self::Porter => simple_tokens(input)
                .into_iter()
                .map(|mut token| {
                    token.text = porter_stem(&token.text);
                    token
                })
                .collect(),
            Self::Unicode61 { remove_diacritics } => {
                unicode61_tokens(input, *remove_diacritics != 0)
            }
        }
    }

    /// Tokenizes `input` into normalized term strings only.
    pub(crate) fn terms(&self, input: &str) -> Vec<String> {
        self.tokenize(input)
            .into_iter()
            .map(|token| token.text)
            .collect()
    }
}

fn simple_tokens(input: &str) -> Vec<Token> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, &byte) in bytes.iter().enumerate() {
        let is_token = byte.is_ascii_alphanumeric() || byte >= 0x80;
        if is_token {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            tokens.push(make_simple_token(input, begin, index));
        }
    }
    if let Some(begin) = start {
        tokens.push(make_simple_token(input, begin, bytes.len()));
    }
    tokens
}

fn make_simple_token(input: &str, start: usize, end: usize) -> Token {
    let slice = &input[start..end];
    let bytes: Vec<u8> = slice
        .bytes()
        .map(|byte| {
            if byte.is_ascii_uppercase() {
                byte.to_ascii_lowercase()
            } else {
                byte
            }
        })
        .collect();
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    Token { text, start, end }
}

fn unicode61_tokens(input: &str, remove_diacritics: bool) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut start = None;
    let mut end = 0usize;
    for (index, ch) in input.char_indices() {
        let width = ch.len_utf8();
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(index);
            }
            push_folded(&mut current, ch, remove_diacritics);
            end = index + width;
        } else if is_combining_mark(ch) {
            // Combining marks continue a token (and vanish when diacritics
            // are removed).
            if start.is_some() {
                if !remove_diacritics {
                    current.push(ch);
                }
                end = index + width;
            }
        } else if let Some(begin) = start.take() {
            tokens.push(Token {
                text: std::mem::take(&mut current),
                start: begin,
                end,
            });
        }
    }
    if let Some(begin) = start {
        tokens.push(Token {
            text: current,
            start: begin,
            end,
        });
    }
    tokens
}

fn push_folded(out: &mut String, ch: char, remove_diacritics: bool) {
    if remove_diacritics && let Some(base) = strip_diacritic(ch) {
        if base != '\0' {
            out.push(base);
        }
        return;
    }
    for lower in ch.to_lowercase() {
        out.push(lower);
    }
}

fn is_combining_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// Maps a precomposed Latin character to its base letter, returning `'\0'`
/// for a leading combining mark that should be dropped.
fn strip_diacritic(ch: char) -> Option<char> {
    let lower = ch.to_ascii_lowercase();
    let base = if matches!(lower, 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą') {
        'a'
    } else if matches!(lower, 'ç' | 'ć' | 'ĉ' | 'ċ' | 'č') {
        'c'
    } else if matches!(lower, 'ď' | 'đ') {
        'd'
    } else if matches!(lower, 'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě') {
        'e'
    } else if matches!(lower, 'ĝ' | 'ğ' | 'ġ' | 'ģ') {
        'g'
    } else if matches!(lower, 'ĥ' | 'ħ') {
        'h'
    } else if matches!(lower, 'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı') {
        'i'
    } else if lower == 'ĵ' {
        'j'
    } else if lower == 'ķ' {
        'k'
    } else if matches!(lower, 'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł') {
        'l'
    } else if matches!(lower, 'ñ' | 'ń' | 'ņ' | 'ň') {
        'n'
    } else if matches!(lower, 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő') {
        'o'
    } else if matches!(lower, 'ŕ' | 'ŗ' | 'ř') {
        'r'
    } else if matches!(lower, 'ś' | 'ŝ' | 'ş' | 'š') {
        's'
    } else if matches!(lower, 'ţ' | 'ť' | 'ŧ') {
        't'
    } else if matches!(
        lower,
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų'
    ) {
        'u'
    } else if lower == 'ŵ' {
        'w'
    } else if matches!(lower, 'ý' | 'ÿ' | 'ŷ') {
        'y'
    } else if matches!(lower, 'ź' | 'ż' | 'ž') {
        'z'
    } else if lower == 'æ' {
        'a'
    } else if lower == 'œ' {
        'o'
    } else if lower == 'ß' {
        's'
    } else if is_combining_mark(ch) {
        return Some('\0');
    } else {
        return None;
    };
    Some(if ch.is_uppercase() {
        base.to_ascii_uppercase()
    } else {
        base
    })
}

// ---------------------------------------------------------------------------
// Porter stemmer
// ---------------------------------------------------------------------------

/// Stems a lowercase ASCII word with the Porter stemmer.
#[allow(clippy::too_many_lines, clippy::items_after_statements)]
pub(crate) fn porter_stem(word: &str) -> String {
    if word.is_empty() || word.len() > 64 || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return word.to_owned();
    }
    let bytes = word.as_bytes();
    if bytes.len() <= 2 {
        return word.to_owned();
    }

    fn cons(bytes: &[u8], index: usize) -> bool {
        match bytes[index] {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => index == 0 || !cons(bytes, index - 1),
            _ => true,
        }
    }

    /// Measure of the VC sequence count of `bytes[..length]`.
    fn measure(bytes: &[u8], length: usize) -> usize {
        let mut count = 0usize;
        let mut index = 0usize;
        loop {
            while index < length && !cons(bytes, index) {
                index += 1;
            }
            if index >= length {
                break;
            }
            // We are in a consonant run.
            while index < length && cons(bytes, index) {
                index += 1;
            }
            if index >= length {
                break;
            }
            // A vowel run completes one VC group.
            while index < length && !cons(bytes, index) {
                index += 1;
            }
            count += 1;
        }
        count
    }

    fn has_vowel(bytes: &[u8], length: usize) -> bool {
        (0..length).any(|index| !cons(bytes, index))
    }

    fn double_consonant(bytes: &[u8], index: usize) -> bool {
        index >= 1 && bytes[index] == bytes[index - 1] && cons(bytes, index)
    }

    fn cvc(bytes: &[u8], index: usize) -> bool {
        if index < 2 || !cons(bytes, index) || cons(bytes, index - 1) || !cons(bytes, index - 2) {
            return false;
        }
        !matches!(bytes[index], b'w' | b'x' | b'y')
    }

    let mut buffer = bytes.to_vec();
    let mut k = buffer.len();

    let ends_with = |buffer: &[u8], k: usize, suffix: &[u8]| {
        k >= suffix.len() && &buffer[k - suffix.len()..k] == suffix
    };

    // Step 1a
    if ends_with(&buffer, k, b"sses") || ends_with(&buffer, k, b"ies") {
        k -= 2;
    } else if ends_with(&buffer, k, b"s") && !ends_with(&buffer, k, b"ss") {
        k -= 1;
    }

    // Step 1b
    if ends_with(&buffer, k, b"eed") {
        if measure(&buffer, k - 3) > 0 {
            k -= 1;
        }
    } else {
        let mut strip = 0usize;
        if ends_with(&buffer, k, b"ed") && has_vowel(&buffer, k - 2) {
            strip = 2;
        } else if ends_with(&buffer, k, b"ing") && has_vowel(&buffer, k - 3) {
            strip = 3;
        }
        if strip > 0 {
            k -= strip;
            if ends_with(&buffer, k, b"at")
                || ends_with(&buffer, k, b"bl")
                || ends_with(&buffer, k, b"iz")
            {
                buffer[k] = b'e';
                k += 1;
            } else if double_consonant(&buffer, k - 1)
                && !matches!(buffer[k - 1], b'l' | b's' | b'z')
            {
                k -= 1;
            } else if measure(&buffer, k) == 0 && cvc(&buffer, k - 1) {
                buffer[k] = b'e';
                k += 1;
            }
        }
    }

    // Step 1c
    if ends_with(&buffer, k, b"y") && has_vowel(&buffer, k - 1) {
        buffer[k - 1] = b'i';
    }

    // Step 2
    const STEP2: &[(&[u8], &[u8])] = &[
        (b"ational", b"ate"),
        (b"tional", b"tion"),
        (b"enci", b"ence"),
        (b"anci", b"ance"),
        (b"izer", b"ize"),
        (b"abli", b"able"),
        (b"alli", b"al"),
        (b"entli", b"ent"),
        (b"eli", b"e"),
        (b"ousli", b"ous"),
        (b"ization", b"ize"),
        (b"ation", b"ate"),
        (b"ator", b"ate"),
        (b"alism", b"al"),
        (b"iveness", b"ive"),
        (b"fulness", b"ful"),
        (b"ousness", b"ous"),
        (b"aliti", b"al"),
        (b"iviti", b"ive"),
        (b"biliti", b"ble"),
        (b"logi", b"log"),
    ];
    for (suffix, replacement) in STEP2 {
        if ends_with(&buffer, k, suffix) {
            let base = k - suffix.len();
            if measure(&buffer, base) > 0 {
                buffer[base..base + replacement.len()].copy_from_slice(replacement);
                k = base + replacement.len();
            }
            break;
        }
    }

    // Step 3
    const STEP3: &[(&[u8], &[u8])] = &[
        (b"icate", b"ic"),
        (b"ative", b""),
        (b"alize", b"al"),
        (b"iciti", b"ic"),
        (b"ical", b"ic"),
        (b"ful", b""),
        (b"ness", b""),
    ];
    for (suffix, replacement) in STEP3 {
        if ends_with(&buffer, k, suffix) {
            let base = k - suffix.len();
            if measure(&buffer, base) > 0 {
                buffer[base..base + replacement.len()].copy_from_slice(replacement);
                k = base + replacement.len();
            }
            break;
        }
    }

    // Step 4
    const STEP4: &[&[u8]] = &[
        b"al", b"ance", b"ence", b"er", b"ic", b"able", b"ible", b"ant", b"ement", b"ment", b"ent",
        b"ou", b"ism", b"ate", b"iti", b"ous", b"ive", b"ize", b"ion",
    ];
    for suffix in STEP4 {
        if ends_with(&buffer, k, suffix) {
            let base = k - suffix.len();
            let ok = if *suffix == b"ion" {
                base >= 1 && matches!(buffer[base - 1], b's' | b't') && measure(&buffer, base) > 1
            } else {
                measure(&buffer, base) > 1
            };
            if ok {
                k = base;
            }
            break;
        }
    }

    // Step 5a
    if k > 0 && buffer[k - 1] == b'e' {
        let stem = k - 1;
        let m = measure(&buffer, stem);
        if m > 1 || (m == 1 && !cvc(&buffer, stem.saturating_sub(1))) {
            k = stem;
        }
    }

    // Step 5b
    if k > 1 && buffer[k - 1] == b'l' && double_consonant(&buffer, k - 1) && measure(&buffer, k) > 1
    {
        k -= 1;
    }

    String::from_utf8_lossy(&buffer[..k]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_tokenizer_splits_ascii() {
        let tokens = Tokenizer::Simple.tokenize("Hello, world! 123");
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            vec!["hello", "world", "123"]
        );
        assert_eq!((tokens[0].start, tokens[0].end), (0, 5));
        assert_eq!((tokens[1].start, tokens[1].end), (7, 12));
    }

    #[test]
    fn unicode61_strips_diacritics() {
        let tokens = Tokenizer::Unicode61 {
            remove_diacritics: 1,
        }
        .tokenize("Café naïve");
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            vec!["cafe", "naive"]
        );
        let tokens = Tokenizer::Unicode61 {
            remove_diacritics: 0,
        }
        .tokenize("Café naïve");
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            vec!["café", "naïve"]
        );
    }

    #[test]
    fn porter_stems_common_words() {
        for (word, stem) in [
            ("running", "run"),
            ("runner", "runner"),
            ("runs", "run"),
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("relational", "relat"),
            ("conditional", "condit"),
            ("happy", "happi"),
        ] {
            assert_eq!(porter_stem(word), stem, "{word}");
        }
    }
}
