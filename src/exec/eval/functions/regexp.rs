//! POSIX extended regular expressions, ported from SQLite's
//! `ext/misc/regexp.c`.
//!
//! The shell registers `regexp(PATTERN, STRING)` and its case-insensitive
//! variant `regexpi(PATTERN, STRING)`, which also implement the SQLite
//! `REGEXP` operator. The matcher is a bounded NFA so it never backtracks
//! exponentially.

use std::borrow::Cow;

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

const RE_OP_MATCH: u8 = 1;
const RE_OP_ANY: u8 = 2;
const RE_OP_ANYSTAR: u8 = 3;
const RE_OP_FORK: u8 = 4;
const RE_OP_GOTO: u8 = 5;
const RE_OP_ACCEPT: u8 = 6;
const RE_OP_CC_INC: u8 = 7;
const RE_OP_CC_EXC: u8 = 8;
const RE_OP_CC_VALUE: u8 = 9;
const RE_OP_CC_RANGE: u8 = 10;
const RE_OP_WORD: u8 = 11;
const RE_OP_NOTWORD: u8 = 12;
const RE_OP_DIGIT: u8 = 13;
const RE_OP_NOTDIGIT: u8 = 14;
const RE_OP_SPACE: u8 = 15;
const RE_OP_NOTSPACE: u8 = 16;
const RE_OP_BOUNDARY: u8 = 17;
const RE_OP_ATSTART: u8 = 18;
const RE_OP_ATEND: u8 = 19;

const RE_ESCAPES: &[u8] = b"afnrtv\\()*.+?[$^{|}]-";
const RE_TRANS: &[u8] = b"\x07\x0c\n\r\t\x0b";
const RE_EOF: i32 = 0;
const RE_START: i32 = 0x0fff_ffff;
const RE_MAX_DEPTH: usize = 1000;
/// `SQLITE_LIMIT_LIKE_PATTERN_LENGTH` default and `re_maxnfa` of it.
const RE_MAX_PATTERN: usize = 50_000;
const RE_MAX_NFA: usize = 75 + RE_MAX_PATTERN / 2;

struct ReInput<'a> {
    z: &'a [u8],
    i: usize,
    mx: usize,
}

impl ReInput<'_> {
    /// Port of `re_next_char`: decodes one UTF-8 character with SQLite's
    /// replacement rules.
    fn next_char(&mut self) -> u32 {
        if self.i >= self.mx {
            return 0;
        }
        let mut c = u32::from(self.z[self.i]);
        self.i += 1;
        if c >= 0x80 {
            if (c & 0xe0) == 0xc0 && self.i < self.mx && (self.z[self.i] & 0xc0) == 0x80 {
                c = ((c & 0x1f) << 6) | u32::from(self.z[self.i] & 0x3f);
                self.i += 1;
                if c < 0x80 {
                    c = 0xfffd;
                }
            } else if (c & 0xf0) == 0xe0
                && self.i + 1 < self.mx
                && (self.z[self.i] & 0xc0) == 0x80
                && (self.z[self.i + 1] & 0xc0) == 0x80
            {
                c = ((c & 0x0f) << 12)
                    | (u32::from(self.z[self.i] & 0x3f) << 6)
                    | u32::from(self.z[self.i + 1] & 0x3f);
                self.i += 2;
                if c <= 0x7ff || (0xd800..=0xdfff).contains(&c) {
                    c = 0xfffd;
                }
            } else if (c & 0xf8) == 0xf0
                && self.i + 2 < self.mx
                && (self.z[self.i] & 0xc0) == 0x80
                && (self.z[self.i + 1] & 0xc0) == 0x80
                && (self.z[self.i + 2] & 0xc0) == 0x80
            {
                c = ((c & 0x07) << 18)
                    | (u32::from(self.z[self.i] & 0x3f) << 12)
                    | (u32::from(self.z[self.i + 1] & 0x3f) << 6)
                    | u32::from(self.z[self.i + 2] & 0x3f);
                self.i += 3;
                if c <= 0xffff || c > 0x0010_ffff {
                    c = 0xfffd;
                }
            } else {
                c = 0xfffd;
            }
        }
        c
    }
}

fn word_char(c: u32) -> bool {
    matches!(c as u8, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_') && c < 128
}

fn digit_char(c: u32) -> bool {
    c < 128 && (c as u8).is_ascii_digit()
}

fn space_char(c: u32) -> bool {
    matches!(c as u8, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) && c < 128
}

fn add_state(set: &mut Vec<usize>, new_state: usize) {
    if !set.contains(&new_state) {
        set.push(new_state);
    }
}

struct ReCompiled<'a> {
    s_in: ReInput<'a>,
    z_err: Option<&'static str>,
    a_op: Vec<u8>,
    a_arg: Vec<i32>,
    no_case: bool,
    n_state: usize,
    n_alloc: usize,
    mx_alloc: usize,
    n_depth: usize,
}

impl ReCompiled<'_> {
    fn peek(&self) -> u8 {
        if self.s_in.i < self.s_in.mx {
            self.s_in.z[self.s_in.i]
        } else {
            0
        }
    }

    fn next_char(&mut self) -> u32 {
        let mut input = ReInput {
            z: self.s_in.z,
            i: self.s_in.i,
            mx: self.s_in.mx,
        };
        let mut c = input.next_char();
        if self.no_case && (u32::from(b'A')..=u32::from(b'Z')).contains(&c) {
            c += u32::from(b'a' - b'A');
        }
        self.s_in.i = input.i;
        c
    }

    fn resize(&mut self, n: usize) -> bool {
        if n > self.mx_alloc {
            self.z_err = Some("REGEXP pattern too big");
            return false;
        }
        self.n_alloc = n;
        self.a_op.reserve(n.saturating_sub(self.a_op.len()));
        self.a_arg.reserve(n.saturating_sub(self.a_arg.len()));
        true
    }

    fn insert(&mut self, before: usize, op: u8, arg: i32) -> usize {
        if self.n_alloc <= self.n_state && !self.resize(self.n_alloc * 2) {
            return 0;
        }
        self.a_op.insert(before, op);
        self.a_arg.insert(before, arg);
        self.n_state += 1;
        before
    }

    fn append(&mut self, op: u8, arg: i32) -> usize {
        self.insert(self.n_state, op, arg)
    }

    fn copy_opcodes(&mut self, start: usize, count: usize) {
        if self.n_state + count >= self.n_alloc {
            let needed = self.n_alloc * 2 + count;
            if !self.resize(needed) {
                return;
            }
        }
        let ops: Vec<u8> = self.a_op[start..start + count].to_vec();
        let args: Vec<i32> = self.a_arg[start..start + count].to_vec();
        self.a_op.extend_from_slice(&ops);
        self.a_arg.extend_from_slice(&args);
        self.n_state += count;
    }

    fn hex(c: u8, value: &mut u32) -> bool {
        let digit = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => return false,
        };
        *value = *value * 16 + u32::from(digit);
        true
    }

    fn esc_char(&mut self) -> std::result::Result<u32, &'static str> {
        if self.s_in.i >= self.s_in.mx {
            return Err("unknown \\ escape");
        }
        let c = self.s_in.z[self.s_in.i];
        if c == b'u' && self.s_in.i + 4 < self.s_in.mx {
            let z = &self.s_in.z[self.s_in.i..];
            let mut v = 0u32;
            if Self::hex(z[1], &mut v)
                && Self::hex(z[2], &mut v)
                && Self::hex(z[3], &mut v)
                && Self::hex(z[4], &mut v)
            {
                self.s_in.i += 5;
                return Ok(v);
            }
        }
        if c == b'x' && self.s_in.i + 2 < self.s_in.mx {
            let z = &self.s_in.z[self.s_in.i..];
            let mut v = 0u32;
            if Self::hex(z[1], &mut v) && Self::hex(z[2], &mut v) {
                self.s_in.i += 3;
                return Ok(v);
            }
        }
        if let Some(position) = RE_ESCAPES.iter().position(|&escape| escape == c) {
            let value = if position < RE_TRANS.len() {
                RE_TRANS[position]
            } else {
                c
            };
            self.s_in.i += 1;
            return Ok(u32::from(value));
        }
        Err("unknown \\ escape")
    }

    fn subcompile_re(&mut self) -> Option<&'static str> {
        let i_start = self.n_state;
        if let Some(err) = self.subcompile_string() {
            return Some(err);
        }
        while self.peek() == b'|' {
            let i_end = self.n_state;
            self.insert(i_start, RE_OP_FORK, (i_end + 2 - i_start) as i32);
            let i_goto = self.append(RE_OP_GOTO, 0);
            self.s_in.i += 1;
            if let Some(err) = self.subcompile_string() {
                return Some(err);
            }
            self.a_arg[i_goto] = (self.n_state - i_goto) as i32;
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    fn subcompile_string(&mut self) -> Option<&'static str> {
        let mut prev: Option<usize> = None;
        loop {
            let c = self.next_char();
            if c == 0 {
                break;
            }
            // The C implementation operates on code points; non-ASCII
            // characters are never operators, so they fall through to the
            // literal branch.
            let byte = if c > 0x7f { 0xff } else { c as u8 };
            let start = self.n_state;
            match byte {
                b'|' | b')' => {
                    self.s_in.i -= 1;
                    return None;
                }
                b'(' => {
                    if self.n_depth >= RE_MAX_DEPTH {
                        return Some("REGEXP pattern nested too deep");
                    }
                    self.n_depth += 1;
                    if let Some(err) = self.subcompile_re() {
                        self.n_depth -= 1;
                        return Some(err);
                    }
                    self.n_depth -= 1;
                    if self.peek() != b')' {
                        return Some("unmatched '('");
                    }
                    self.s_in.i += 1;
                }
                b'.' => {
                    if self.peek() == b'*' {
                        self.append(RE_OP_ANYSTAR, 0);
                        self.s_in.i += 1;
                    } else {
                        self.append(RE_OP_ANY, 0);
                    }
                }
                b'*' => {
                    let Some(i_prev) = prev else {
                        return Some("'*' without operand");
                    };
                    self.insert(i_prev, RE_OP_GOTO, (self.n_state - i_prev + 1) as i32);
                    self.append(RE_OP_FORK, (i_prev as i32) - self.n_state as i32 + 1);
                }
                b'+' => {
                    let Some(i_prev) = prev else {
                        return Some("'+' without operand");
                    };
                    self.append(RE_OP_FORK, i_prev as i32 - self.n_state as i32);
                }
                b'?' => {
                    let Some(i_prev) = prev else {
                        return Some("'?' without operand");
                    };
                    self.insert(i_prev, RE_OP_FORK, (self.n_state - i_prev + 1) as i32);
                }
                b'$' => {
                    self.append(RE_OP_ATEND, 0);
                }
                b'^' => {
                    self.append(RE_OP_ATSTART, 0);
                }
                b'{' => {
                    let Some(i_prev) = prev else {
                        return Some("'{m,n}' without operand");
                    };
                    let mut m: u64 = 0;
                    let mut b_open = false;
                    let mut ch = self.peek();
                    while ch.is_ascii_digit() {
                        m = m * 10 + u64::from(ch - b'0');
                        if m * 2 > self.mx_alloc as u64 {
                            return Some("REGEXP pattern too big");
                        }
                        self.s_in.i += 1;
                        ch = self.peek();
                    }
                    let mut n = m;
                    if ch == b',' {
                        self.s_in.i += 1;
                        n = 0;
                        if self.peek() == b'}' {
                            b_open = true;
                        }
                        ch = self.peek();
                        while ch.is_ascii_digit() {
                            n = n * 10 + u64::from(ch - b'0');
                            if n * 2 > self.mx_alloc as u64 {
                                return Some("REGEXP pattern too big");
                            }
                            self.s_in.i += 1;
                            ch = self.peek();
                        }
                    }
                    if ch != b'}' {
                        return Some("unmatched '{'");
                    }
                    if !b_open && n < m {
                        return Some("n less than m in '{m,n}'");
                    }
                    self.s_in.i += 1;
                    let size = self.n_state - i_prev;
                    let mut i_prev = i_prev;
                    if m == 0 && b_open {
                        self.insert(i_prev, RE_OP_GOTO, (size + 1) as i32);
                        self.append(RE_OP_FORK, -(size as i32));
                    } else {
                        if m == 0 {
                            if n == 0 {
                                return Some("both m and n are zero in '{m,n}'");
                            }
                            self.insert(i_prev, RE_OP_FORK, (size + 1) as i32);
                            i_prev += 1;
                            n -= 1;
                        } else {
                            for _ in 1..m {
                                self.copy_opcodes(i_prev, size);
                            }
                        }
                        for _ in m..n {
                            self.append(RE_OP_FORK, (size + 1) as i32);
                            self.copy_opcodes(i_prev, size);
                        }
                        if b_open {
                            self.append(RE_OP_FORK, -(size as i32));
                        }
                    }
                }
                b'[' => {
                    let first = self.n_state;
                    if self.peek() == b'^' {
                        self.append(RE_OP_CC_EXC, 0);
                        self.s_in.i += 1;
                    } else {
                        self.append(RE_OP_CC_INC, 0);
                    }
                    let mut ch = self.next_char();
                    while ch != 0 {
                        if ch == u32::from(b'[') && self.peek() == b':' {
                            return Some("POSIX character classes not supported");
                        }
                        if ch == u32::from(b'\\') {
                            ch = match self.esc_char() {
                                Ok(value) => value,
                                Err(err) => return Some(err),
                            };
                        }
                        if self.peek() == b'-' {
                            self.append(RE_OP_CC_RANGE, ch as i32);
                            self.s_in.i += 1;
                            ch = self.next_char();
                            if ch == u32::from(b'\\') {
                                ch = match self.esc_char() {
                                    Ok(value) => value,
                                    Err(err) => return Some(err),
                                };
                            }
                            self.append(RE_OP_CC_RANGE, ch as i32);
                        } else {
                            self.append(RE_OP_CC_VALUE, ch as i32);
                        }
                        if self.peek() == b']' {
                            self.s_in.i += 1;
                            break;
                        }
                        ch = self.next_char();
                    }
                    if ch == 0 {
                        return Some("unclosed '['");
                    }
                    if self.n_state > first {
                        self.a_arg[first] = (self.n_state - first) as i32;
                    }
                }
                b'\\' => {
                    let special = match self.peek() {
                        b'b' => Some(RE_OP_BOUNDARY),
                        b'd' => Some(RE_OP_DIGIT),
                        b'D' => Some(RE_OP_NOTDIGIT),
                        b's' => Some(RE_OP_SPACE),
                        b'S' => Some(RE_OP_NOTSPACE),
                        b'w' => Some(RE_OP_WORD),
                        b'W' => Some(RE_OP_NOTWORD),
                        _ => None,
                    };
                    if let Some(op) = special {
                        self.s_in.i += 1;
                        self.append(op, 0);
                    } else {
                        let ch = match self.esc_char() {
                            Ok(value) => value,
                            Err(err) => return Some(err),
                        };
                        self.append(RE_OP_MATCH, ch as i32);
                    }
                }
                _ => {
                    self.append(RE_OP_MATCH, c as i32);
                }
            }
            prev = Some(start);
        }
        None
    }
}

fn compile(pattern: &[u8], no_case: bool) -> std::result::Result<ReCompiled<'_>, &'static str> {
    let mut re = ReCompiled {
        s_in: ReInput {
            z: pattern,
            i: 0,
            mx: pattern.len(),
        },
        z_err: None,
        a_op: Vec::new(),
        a_arg: Vec::new(),
        no_case,
        n_state: 0,
        n_alloc: 0,
        mx_alloc: RE_MAX_NFA,
        n_depth: 0,
    };
    if !re.resize(30) {
        return Err(re.z_err.unwrap_or("out of memory"));
    }
    re.append(RE_OP_ANYSTAR, 0);
    if let Some(err) = re.subcompile_re() {
        return Err(err);
    }
    if re.s_in.i >= re.s_in.mx {
        re.append(RE_OP_ACCEPT, 0);
    } else {
        return Err("unrecognized character");
    }
    if re.a_op.get(1) == Some(&RE_OP_ATSTART) {
        re.a_op[0] = RE_OP_GOTO;
        re.a_arg[0] = 1;
    }
    if let Some(err) = re.z_err {
        return Err(err);
    }
    Ok(re)
}

#[allow(clippy::too_many_lines)]
fn value_bytes(value: &Value) -> Cow<'_, [u8]> {
    match value {
        Value::Text(text) => Cow::Borrowed(text.as_bytes()),
        Value::Blob(bytes) => Cow::Borrowed(bytes),
        _ => Cow::Owned(value.to_cli_string().into_bytes()),
    }
}

fn c_bytes(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&byte| byte == 0) {
        Some(index) => &bytes[..index],
        None => bytes,
    }
}

fn re_match(re: &ReCompiled<'_>, input: &[u8]) -> bool {
    let mut input = ReInput {
        z: input,
        i: 0,
        mx: input.len(),
    };
    let mut sets: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut next_idx = 1usize;
    let mut swap = 0usize;
    sets[next_idx].push(0);
    let mut c = RE_START;
    let mut rc = false;
    while c != RE_EOF && !sets[next_idx].is_empty() {
        let c_prev = c;
        c = input.next_char() as i32;
        if re.no_case && (i32::from(b'A')..=i32::from(b'Z')).contains(&c) {
            c += i32::from(b'a' - b'A');
        }
        let this_idx = next_idx;
        let new_next = swap;
        swap = 1 - swap;
        next_idx = new_next;
        sets[next_idx].clear();
        let mut position = 0usize;
        while position < sets[this_idx].len() {
            let x = sets[this_idx][position];
            position += 1;
            match re.a_op[x] {
                RE_OP_MATCH => {
                    if re.a_arg[x] == c {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_ATSTART => {
                    if c_prev == RE_START {
                        add_state(&mut sets[this_idx], x + 1);
                    }
                }
                RE_OP_ATEND => {
                    if c == RE_EOF {
                        add_state(&mut sets[this_idx], x + 1);
                    }
                }
                RE_OP_ANY => {
                    if c != 0 {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_WORD => {
                    if word_char(c as u32) {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_NOTWORD => {
                    if !word_char(c as u32) && c != 0 {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_DIGIT => {
                    if digit_char(c as u32) {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_NOTDIGIT => {
                    if !digit_char(c as u32) && c != 0 {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_SPACE => {
                    if space_char(c as u32) {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_NOTSPACE => {
                    if !space_char(c as u32) && c != 0 {
                        add_state(&mut sets[next_idx], x + 1);
                    }
                }
                RE_OP_BOUNDARY => {
                    if word_char(c as u32) != word_char(c_prev as u32) {
                        add_state(&mut sets[this_idx], x + 1);
                    }
                }
                RE_OP_ANYSTAR => {
                    add_state(&mut sets[next_idx], x);
                    add_state(&mut sets[this_idx], x + 1);
                }
                RE_OP_FORK => {
                    let target = x as i32 + re.a_arg[x];
                    add_state(&mut sets[this_idx], target as usize);
                    add_state(&mut sets[this_idx], x + 1);
                }
                RE_OP_GOTO => {
                    let target = x as i32 + re.a_arg[x];
                    add_state(&mut sets[this_idx], target as usize);
                }
                RE_OP_ACCEPT => {
                    rc = true;
                    return rc;
                }
                RE_OP_CC_EXC | RE_OP_CC_INC => {
                    if re.a_op[x] == RE_OP_CC_EXC && c == 0 {
                        continue;
                    }
                    let n = re.a_arg[x] as usize;
                    let mut j = 1usize;
                    let mut hit = false;
                    while j < n {
                        if re.a_op[x + j] == RE_OP_CC_VALUE {
                            if re.a_arg[x + j] == c {
                                hit = true;
                                break;
                            }
                            j += 1;
                        } else {
                            if re.a_arg[x + j] <= c && re.a_arg[x + j + 1] >= c {
                                hit = true;
                                break;
                            }
                            j += 2;
                        }
                    }
                    if re.a_op[x] == RE_OP_CC_EXC {
                        hit = !hit;
                    }
                    if hit {
                        add_state(&mut sets[next_idx], x + n);
                    }
                }
                _ => {}
            }
        }
    }
    for &mut_state in &sets[next_idx] {
        let mut x = mut_state;
        while re.a_op[x] == RE_OP_GOTO {
            x = (x as i32 + re.a_arg[x]) as usize;
        }
        if re.a_op[x] == RE_OP_ACCEPT {
            rc = true;
            break;
        }
    }
    rc
}

/// `regexp(PATTERN, STRING)` and `regexpi(PATTERN, STRING)`.
pub(super) fn regexp(name: &str, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(Error::Function(name.to_owned()));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let pattern = value_bytes(&args[0]);
    if pattern.len() > RE_MAX_PATTERN {
        return Err(Error::Message("REGEXP pattern too big".to_owned()));
    }
    let no_case = name.eq_ignore_ascii_case("regexpi");
    let compiled = compile(c_bytes(&pattern), no_case)
        .map_err(|message| Error::Message(message.to_owned()))?;
    if args[1].is_null() {
        return Ok(Value::Null);
    }
    let text = value_bytes(&args[1]);
    let matched = re_match(&compiled, c_bytes(&text));
    Ok(Value::Integer(i64::from(matched)))
}
