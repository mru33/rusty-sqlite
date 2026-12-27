//! A small regular-expression matcher for `.check --regexp`.
//!
//! It supports the common POSIX extended forms: literals, `.`, character
//! classes (`[abc]`, `[^a-z]`), the `*`, `+` and `?` quantifiers, anchors
//! `^`/`$`, escapes and top-level `|` alternation. Groups are not supported.

/// One parsed regex element.
enum Token {
    Literal(char),
    Any,
    Class {
        items: Vec<ClassItem>,
        negated: bool,
    },
    Star(Box<Token>),
    Plus(Box<Token>),
    Optional(Box<Token>),
    Start,
    End,
}

/// One member of a character class.
enum ClassItem {
    Char(char),
    Range(char, char),
}

/// Whether `pattern` matches anywhere in `text`.
pub fn is_match(pattern: &str, text: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    for branch in split_alternation(pattern) {
        let tokens = parse(branch);
        if (0..=text.len()).any(|start| match_sequence(&tokens, &text, start).is_some()) {
            return true;
        }
    }
    false
}

/// Splits a pattern on unescaped `|` outside character classes.
fn split_alternation(pattern: &str) -> Vec<&str> {
    let bytes = pattern.as_bytes();
    let mut branches = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut in_class = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else {
            match byte {
                b'\\' => escaped = true,
                b'[' => in_class = true,
                b']' => in_class = false,
                b'|' if !in_class => {
                    branches.push(&pattern[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        index += 1;
    }
    branches.push(&pattern[start..]);
    branches
}

/// Parses one alternation branch into tokens.
fn parse(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens: Vec<Token> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let token = match chars[index] {
            '^' => Token::Start,
            '$' => Token::End,
            '.' => Token::Any,
            '[' => {
                let (token, next) = parse_class(&chars, index);
                index = next;
                token
            }
            '\\' => {
                index += 1;
                let escaped = chars.get(index).copied().unwrap_or('\\');
                match escaped {
                    'd' => Token::Class {
                        items: vec![ClassItem::Range('0', '9')],
                        negated: false,
                    },
                    'D' => Token::Class {
                        items: vec![ClassItem::Range('0', '9')],
                        negated: true,
                    },
                    's' => Token::Class {
                        items: vec![
                            ClassItem::Char(' '),
                            ClassItem::Char('\t'),
                            ClassItem::Char('\n'),
                            ClassItem::Char('\r'),
                            ClassItem::Char('\x0C'),
                        ],
                        negated: false,
                    },
                    'S' => Token::Class {
                        items: vec![
                            ClassItem::Char(' '),
                            ClassItem::Char('\t'),
                            ClassItem::Char('\n'),
                            ClassItem::Char('\r'),
                            ClassItem::Char('\x0C'),
                        ],
                        negated: true,
                    },
                    'w' => Token::Class {
                        items: vec![
                            ClassItem::Range('a', 'z'),
                            ClassItem::Range('A', 'Z'),
                            ClassItem::Range('0', '9'),
                            ClassItem::Char('_'),
                        ],
                        negated: false,
                    },
                    'W' => Token::Class {
                        items: vec![
                            ClassItem::Range('a', 'z'),
                            ClassItem::Range('A', 'Z'),
                            ClassItem::Range('0', '9'),
                            ClassItem::Char('_'),
                        ],
                        negated: true,
                    },
                    'n' => Token::Literal('\n'),
                    't' => Token::Literal('\t'),
                    'r' => Token::Literal('\r'),
                    'f' => Token::Literal('\x0C'),
                    other => Token::Literal(other),
                }
            }
            other => Token::Literal(other),
        };
        tokens.push(token);
        index += 1;
        // Postfix quantifiers apply to the token just pushed.
        match chars.get(index) {
            Some('*') => {
                let last = tokens.pop().unwrap();
                tokens.push(Token::Star(Box::new(last)));
                index += 1;
            }
            Some('+') => {
                let last = tokens.pop().unwrap();
                tokens.push(Token::Plus(Box::new(last)));
                index += 1;
            }
            Some('?') => {
                let last = tokens.pop().unwrap();
                tokens.push(Token::Optional(Box::new(last)));
                index += 1;
            }
            _ => {}
        }
    }
    tokens
}

/// Parses `[...]` starting at `start`, returning the token and the index
/// after the closing bracket.
fn parse_class(chars: &[char], start: usize) -> (Token, usize) {
    let mut index = start + 1;
    let negated = chars.get(index) == Some(&'^');
    if negated {
        index += 1;
    }
    let mut items = Vec::new();
    if chars.get(index) == Some(&']') {
        items.push(ClassItem::Char(']'));
        index += 1;
    }
    while index < chars.len() && chars[index] != ']' {
        let first = if chars[index] == '\\' {
            index += 1;
            let escaped = chars.get(index).copied().unwrap_or('\\');
            match escaped {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'f' => '\x0C',
                other => other,
            }
        } else {
            chars[index]
        };
        if chars.get(index + 1) == Some(&'-')
            && chars.get(index + 2).is_some_and(|next| *next != ']')
        {
            let last = if chars[index + 2] == '\\' {
                match chars.get(index + 3).copied().unwrap_or('\\') {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'f' => '\x0C',
                    other => other,
                }
            } else {
                chars[index + 2]
            };
            let consumed = if chars[index + 2] == '\\' { 4 } else { 3 };
            items.push(ClassItem::Range(first, last));
            index += consumed;
        } else {
            items.push(ClassItem::Char(first));
            index += 1;
        }
    }
    (
        Token::Class { items, negated },
        (index + 1).min(chars.len()),
    )
}

/// Tries to match the token sequence at `position`, returning the end
/// position on success.
fn match_sequence(tokens: &[Token], text: &[char], position: usize) -> Option<usize> {
    let Some((token, rest)) = tokens.split_first() else {
        return Some(position);
    };
    match token {
        Token::Start => (position == 0)
            .then(|| match_sequence(rest, text, position))
            .flatten(),
        Token::End => (position == text.len())
            .then(|| match_sequence(rest, text, position))
            .flatten(),
        Token::Star(inner) => {
            let mut positions = vec![position];
            let mut current = position;
            while let Some(end) = match_one(inner, text, current) {
                if end == current {
                    break;
                }
                current = end;
                positions.push(current);
            }
            positions
                .iter()
                .rev()
                .find_map(|&start| match_sequence(rest, text, start))
        }
        Token::Plus(inner) => {
            let mut positions = Vec::new();
            let mut current = position;
            while let Some(end) = match_one(inner, text, current) {
                if end == current {
                    break;
                }
                current = end;
                positions.push(current);
            }
            positions
                .iter()
                .rev()
                .find_map(|&start| match_sequence(rest, text, start))
        }
        Token::Optional(inner) => match_one(inner, text, position)
            .and_then(|end| match_sequence(rest, text, end))
            .or_else(|| match_sequence(rest, text, position)),
        other => match_one(other, text, position).and_then(|end| match_sequence(rest, text, end)),
    }
}

/// Matches one non-quantified token at `position`.
fn match_one(token: &Token, text: &[char], position: usize) -> Option<usize> {
    let character = text.get(position)?;
    let matched = match token {
        Token::Literal(literal) => *character == *literal,
        Token::Any => true,
        Token::Class { items, negated } => {
            let found = items.iter().any(|item| match item {
                ClassItem::Char(expected) => character == expected,
                ClassItem::Range(first, last) => first <= character && character <= last,
            });
            found != *negated
        }
        _ => return None,
    };
    matched.then_some(position + 1)
}

#[cfg(test)]
mod tests {
    use super::is_match;

    #[test]
    fn common_patterns() {
        assert!(is_match("[0-9]", "value 42"));
        assert!(!is_match("[0-9]", "no digits"));
        assert!(!is_match("^1$", "1\n"));
        assert!(is_match("a+b", "aaab"));
        assert!(is_match("colou?r", "my color"));
        assert!(is_match("cat|dog", "a dog"));
        assert!(is_match(r"a\.b", "a.b"));
        assert!(!is_match(r"a\.b", "axb"));
        assert!(is_match(".*", ""));
        assert!(!is_match("^2", "1\n"));
    }
}
