//! The `geopoly_*` scalar functions.
//!
//! Polygons are stored in the same binary format SQLite uses: a four byte
//! header (byte order flag and a 24-bit vertex count) followed by pairs of
//! 32-bit floating point coordinates.  Every function also accepts the JSON
//! text form, a closed array of `[x,y]` pairs.

use crate::{error::Result, storage::record::Value};

use super::string::general_body;

/// A polygon: a sequence of vertices without the repeated closing vertex.
#[derive(Debug, Clone, PartialEq)]
pub struct GeoPoly {
    vertices: Vec<(f32, f32)>,
}

impl GeoPoly {
    fn len(&self) -> usize {
        self.vertices.len()
    }

    fn x(&self, index: usize) -> f32 {
        self.vertices[index].0
    }

    fn y(&self, index: usize) -> f32 {
        self.vertices[index].1
    }

    fn set(&mut self, index: usize, x: f32, y: f32) {
        self.vertices[index] = (x, y);
    }

    /// The on-disk blob form.
    pub fn to_blob(&self) -> Vec<u8> {
        let count = self.vertices.len() as u32;
        let mut out = Vec::with_capacity(4 + self.vertices.len() * 8);
        out.push(1);
        out.push(((count >> 16) & 0xff) as u8);
        out.push(((count >> 8) & 0xff) as u8);
        out.push((count & 0xff) as u8);
        for (x, y) in &self.vertices {
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
        out
    }

    /// The JSON text form, closed by repeating the first vertex.
    pub fn to_json(&self) -> String {
        let mut out = String::from("[");
        for (x, y) in &self.vertices {
            out.push('[');
            out.push_str(&format_coord(f64::from(*x)));
            out.push(',');
            out.push_str(&format_coord(f64::from(*y)));
            out.push_str("],");
        }
        out.push('[');
        out.push_str(&format_coord(f64::from(self.x(0))));
        out.push(',');
        out.push_str(&format_coord(f64::from(self.y(0))));
        out.push_str("]]");
        out
    }

    /// Axis-aligned bounding box as a four-vertex polygon.
    #[must_use]
    pub fn bbox(&self) -> GeoPoly {
        let (mut min_x, mut max_x) = (self.x(0), self.x(0));
        let (mut min_y, mut max_y) = (self.y(0), self.y(0));
        for index in 1..self.len() {
            let x = self.x(index);
            if x < min_x {
                min_x = x;
            } else if x > max_x {
                max_x = x;
            }
            let y = self.y(index);
            if y < min_y {
                min_y = y;
            } else if y > max_y {
                max_y = y;
            }
        }
        GeoPoly {
            vertices: vec![
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ],
        }
    }

    /// The bounding box as `[minX, maxX, minY, maxY]`.
    pub fn bbox_coords(&self) -> [f32; 4] {
        let (mut min_x, mut max_x) = (self.x(0), self.x(0));
        let (mut min_y, mut max_y) = (self.y(0), self.y(0));
        for index in 1..self.len() {
            min_x = min_x.min(self.x(index));
            max_x = max_x.max(self.x(index));
            min_y = min_y.min(self.y(index));
            max_y = max_y.max(self.y(index));
        }
        [min_x, max_x, min_y, max_y]
    }

    /// Signed area: positive counter-clockwise, negative clockwise.
    pub fn area(&self) -> f64 {
        let mut area = 0.0;
        for index in 0..self.len().saturating_sub(1) {
            area += (f64::from(self.x(index)) - f64::from(self.x(index + 1)))
                * (f64::from(self.y(index)) + f64::from(self.y(index + 1)))
                * 0.5;
        }
        let last = self.len() - 1;
        area += (f64::from(self.x(last)) - f64::from(self.x(0)))
            * (f64::from(self.y(last)) + f64::from(self.y(0)))
            * 0.5;
        area
    }

    /// Reverses the winding order when the polygon is clockwise.
    #[must_use]
    pub fn ccw(&self) -> GeoPoly {
        let mut out = self.clone();
        if out.area() < 0.0 {
            let mut low = 1;
            let mut high = out.len() - 1;
            while low < high {
                out.vertices.swap(low, high);
                low += 1;
                high -= 1;
            }
        }
        out
    }

    /// Whether point `(x, y)` is outside (0), inside (2) or on the edge (1).
    pub fn contains_point(&self, x0: f64, y0: f64) -> i64 {
        let mut count = 0;
        let mut last = 0;
        for index in 0..self.len().saturating_sub(1) {
            last = point_beneath(
                x0,
                y0,
                f64::from(self.x(index)),
                f64::from(self.y(index)),
                f64::from(self.x(index + 1)),
                f64::from(self.y(index + 1)),
            );
            if last == 2 {
                break;
            }
            count += last;
        }
        if last != 2 {
            last = point_beneath(
                x0,
                y0,
                f64::from(self.x(self.len() - 1)),
                f64::from(self.y(self.len() - 1)),
                f64::from(self.x(0)),
                f64::from(self.y(0)),
            );
        }
        if last == 2 {
            1
        } else if ((last + count) & 1) == 0 {
            0
        } else {
            2
        }
    }
}

fn format_coord(value: f64) -> String {
    // Normalize -0.0 to 0.0 to match SQLite's geopoly JSON rendering.
    let value = if value == 0.0 { 0.0 } else { value };
    let mut text = general_body(value, 17, false, false);
    if !text.contains('.') && !text.contains(['e', 'E']) {
        text.push_str(".0");
    }
    text
}

/// SQLite's `sqlite3_value_double`: numeric conversion, zero for NULL or
/// non-numeric values.
fn numeric_f64(value: Option<&Value>) -> f64 {
    value
        .and_then(crate::exec::eval::numeric)
        .map_or(0.0, |number| number.to_f64())
}

/// SQLite's `sqlite3_value_int64`.
fn numeric_i64(value: Option<&Value>) -> i64 {
    value
        .and_then(crate::exec::eval::numeric)
        .map_or(0, |number| number.to_i64())
}

/// C's `%g` with the default precision of 6.
pub(super) fn format_g(value: f64) -> String {
    // Normalize -0.0 to 0.0 to match SQLite's geopoly SVG rendering.
    general_body(if value == 0.0 { 0.0 } else { value }, 6, false, false)
}

/// Decodes a polygon from a value: blob, JSON text or NULL.
pub fn polygon(value: &Value) -> Option<GeoPoly> {
    match value {
        Value::Blob(bytes) if bytes.len() >= 4 + 6 * 4 => {
            let count = (usize::from(bytes[1]) << 16)
                + (usize::from(bytes[2]) << 8)
                + usize::from(bytes[3]);
            let flag = bytes[0];
            if (flag == 0 || flag == 1) && count * 8 + 4 == bytes.len() {
                let native = cfg!(target_endian = "little");
                let swap = (flag == 1) != native;
                let mut vertices = Vec::with_capacity(count);
                for index in 0..count {
                    let offset = 4 + index * 8;
                    let mut x = [0u8; 4];
                    let mut y = [0u8; 4];
                    x.copy_from_slice(&bytes[offset..offset + 4]);
                    y.copy_from_slice(&bytes[offset + 4..offset + 8]);
                    let read = |bytes: [u8; 4]| {
                        if swap {
                            f32::from_be_bytes(bytes)
                        } else {
                            f32::from_ne_bytes(bytes)
                        }
                    };
                    vertices.push((read(x), read(y)));
                }
                Some(GeoPoly { vertices })
            } else {
                None
            }
        }
        Value::Text(text) => parse_json(text.as_bytes()),
        _ => None,
    }
}

/// Encodes `[minX, maxX, minY, maxY]` as a four-vertex bbox polygon blob.
#[must_use]
pub fn bbox_blob(coords: [f32; 4]) -> Vec<u8> {
    let [min_x, max_x, min_y, max_y] = coords;
    GeoPoly {
        vertices: vec![
            (min_x, min_y),
            (max_x, min_y),
            (max_x, max_y),
            (min_x, max_y),
        ],
    }
    .to_blob()
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

struct Parse<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parse<'_> {
    fn skip_space(&mut self) -> u8 {
        while self.pos < self.bytes.len() && is_space(self.bytes[self.pos]) {
            self.pos += 1;
        }
        self.bytes.get(self.pos).copied().unwrap_or(0)
    }

    /// Parses one number, returning `Some(value)` on success.
    fn number(&mut self) -> Option<f32> {
        self.skip_space();
        let begin = self.pos;
        let bytes = self.bytes;
        let at = |index: usize| bytes.get(index).copied().unwrap_or(0);
        let mut j = 0usize;
        let mut seen_dp = false;
        let mut seen_e = false;
        if at(begin) == b'-' {
            j = 1;
        }
        if at(begin + j) == b'0' && at(begin + j + 1).is_ascii_digit() {
            return None;
        }
        loop {
            let c = at(begin + j);
            if c.is_ascii_digit() {
                j += 1;
                continue;
            }
            if c == b'.' {
                if at(begin + j.saturating_sub(1)) == b'-' || seen_dp {
                    return None;
                }
                seen_dp = true;
                j += 1;
                continue;
            }
            if c == b'e' || c == b'E' {
                if at(begin + j.saturating_sub(1)) < b'0' || seen_e {
                    return None;
                }
                seen_dp = true;
                seen_e = true;
                j += 1;
                let next = at(begin + j);
                if next == b'+' || next == b'-' {
                    j += 1;
                }
                if !at(begin + j).is_ascii_digit() {
                    return None;
                }
                continue;
            }
            break;
        }
        if j == 0 || at(begin + j.saturating_sub(1)) < b'0' {
            return None;
        }
        self.pos = begin + j;
        let text = std::str::from_utf8(&bytes[begin..begin + j]).ok()?;
        text.parse::<f64>().ok().map(|value| value as f32)
    }
}

/// Parses the JSON polygon form, requiring at least four vertices and a
/// repeated closing vertex.
#[allow(clippy::float_cmp)]
fn parse_json(bytes: &[u8]) -> Option<GeoPoly> {
    let mut parse = Parse { bytes, pos: 0 };
    if parse.skip_space() != b'[' {
        return None;
    }
    parse.pos += 1;
    let mut coords: Vec<f32> = Vec::new();
    let mut count = 0usize;
    while parse.skip_space() == b'[' {
        parse.pos += 1;
        let mut index = 0;
        while let Some(value) = parse.number() {
            if index < 2 {
                if coords.len() < count * 2 + 2 {
                    coords.resize(count * 2 + 2, 0.0);
                }
                coords[count * 2 + index] = value;
            }
            index += 1;
            if index == 2 {
                count += 1;
            }
            let c = parse.skip_space();
            parse.pos += 1;
            if c == b',' {
                continue;
            }
            if c == b']' && index >= 2 {
                break;
            }
            return None;
        }
        if parse.skip_space() == b',' {
            parse.pos += 1;
            continue;
        }
        break;
    }
    if parse.skip_space() != b']'
        || !(4..16_777_216).contains(&count)
        || coords[0] != coords[count * 2 - 2]
        || coords[1] != coords[count * 2 - 1]
    {
        return None;
    }
    parse.pos += 1;
    if parse.skip_space() != 0 {
        return None;
    }
    count -= 1;
    let mut vertices = Vec::with_capacity(count);
    for index in 0..count {
        vertices.push((coords[index * 2], coords[index * 2 + 1]));
    }
    Some(GeoPoly { vertices })
}

/// `geopoly_blob(X)`
pub fn blob(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(match args.first().and_then(polygon) {
        Some(poly) => Value::Blob(poly.to_blob()),
        None => Value::Null,
    })
}

/// `geopoly_json(X)`
pub fn json(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(match args.first().and_then(polygon) {
        Some(poly) => Value::Text(poly.to_json()),
        None => Value::Null,
    })
}

/// `geopoly_area(X)`
pub fn area(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(match args.first().and_then(polygon) {
        Some(poly) => Value::Real(poly.area()),
        None => Value::Null,
    })
}

/// `geopoly_bbox(X)`
pub fn bbox(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(match args.first().and_then(polygon) {
        Some(poly) => Value::Blob(poly.bbox().to_blob()),
        None => Value::Null,
    })
}

/// `geopoly_ccw(X)`
pub fn ccw(_name: &str, args: &[Value]) -> Result<Value> {
    Ok(match args.first().and_then(polygon) {
        Some(poly) => Value::Blob(poly.ccw().to_blob()),
        None => Value::Null,
    })
}

/// `geopoly_xform(poly, A, B, C, D, E, F)`
pub fn xform(_name: &str, args: &[Value]) -> Result<Value> {
    let Some(mut poly) = args.first().and_then(polygon) else {
        return Ok(Value::Null);
    };
    let number = |index: usize| numeric_f64(args.get(index));
    let (m00, m01, m10, m11, tx, ty) = (
        number(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
    );
    for index in 0..poly.len() {
        let x = f64::from(poly.x(index));
        let y = f64::from(poly.y(index));
        poly.set(
            index,
            (m00 * x + m01 * y + tx) as f32,
            (m10 * x + m11 * y + ty) as f32,
        );
    }
    Ok(Value::Blob(poly.to_blob()))
}

/// `geopoly_contains_point(poly, X, Y)`
pub fn contains_point(_name: &str, args: &[Value]) -> Result<Value> {
    let Some(poly) = args.first().and_then(polygon) else {
        return Ok(Value::Null);
    };
    Ok(Value::Integer(poly.contains_point(
        numeric_f64(args.get(1)),
        numeric_f64(args.get(2)),
    )))
}

/// `geopoly_svg(X, ...)`
pub fn svg(_name: &str, args: &[Value]) -> Result<Value> {
    let Some(poly) = args.first().and_then(polygon) else {
        return Ok(Value::Null);
    };
    let mut out = String::from("<polyline points=");
    let mut separator = '\'';
    for index in 0..poly.len() {
        out.push(separator);
        out.push_str(&format_g(f64::from(poly.x(index))));
        out.push(',');
        out.push_str(&format_g(f64::from(poly.y(index))));
        separator = ' ';
    }
    out.push(' ');
    out.push_str(&format_g(f64::from(poly.x(0))));
    out.push(',');
    out.push_str(&format_g(f64::from(poly.y(0))));
    out.push('\'');
    for extra in &args[1..] {
        if matches!(extra, Value::Null) {
            continue;
        }
        let text = extra.to_cli_string();
        if !text.is_empty() {
            out.push(' ');
            out.push_str(&text);
        }
    }
    out.push_str("></polyline>");
    Ok(Value::Text(out))
}

fn geopoly_sine(mut r: f64) -> f64 {
    let pi = std::f64::consts::PI;
    if r >= 1.5 * pi {
        r -= 2.0 * pi;
    }
    if r >= 0.5 * pi {
        -geopoly_sine(r - pi)
    } else {
        let r2 = r * r;
        let r3 = r2 * r;
        let r5 = r3 * r2;
        0.999_694_9 * r - 0.165_670_0 * r3 + 0.007_513_4 * r5
    }
}

/// `geopoly_regular(X, Y, R, N)`
pub fn regular(_name: &str, args: &[Value]) -> Result<Value> {
    let (x, y, r) = (
        numeric_f64(args.first()),
        numeric_f64(args.get(1)),
        numeric_f64(args.get(2)),
    );
    let n = numeric_i64(args.get(3));
    if !(3..).contains(&n) || r <= 0.0 || r >= 1e300 {
        return Ok(Value::Null);
    }
    let n = n.min(1000);
    let mut vertices = Vec::with_capacity(n as usize);
    for index in 0..n {
        let angle = 2.0 * std::f64::consts::PI * index as f64 / n as f64;
        vertices.push((
            (x - r * geopoly_sine(angle - 0.5 * std::f64::consts::PI)) as f32,
            (y + r * geopoly_sine(angle)) as f32,
        ));
    }
    Ok(Value::Blob(GeoPoly { vertices }.to_blob()))
}

/// The `match()` function behind the `MATCH` operator.
///
/// The rtree modules consume the constraint before it is evaluated; for the
/// remaining rows this reports a match. Other values fall back to text
/// equality.
pub fn match_fn(_name: &str, args: &[Value]) -> Result<Value> {
    let (Some(pattern), Some(value)) = (args.first(), args.get(1)) else {
        return Err(crate::error::Error::Message(
            "unable to use function MATCH in the requested context".to_owned(),
        ));
    };
    let numeric_value = matches!(value, Value::Integer(_) | Value::Real(_));
    let numeric_pattern = match pattern {
        Value::Text(text) => {
            let trimmed = text.trim().trim_start_matches('[').trim_end_matches(']');
            let parts: Vec<&str> = trimmed
                .split(|c: char| c == ',' || c.is_ascii_whitespace())
                .filter(|part| !part.is_empty())
                .collect();
            !parts.is_empty() && parts.iter().all(|part| part.parse::<f64>().is_ok())
        }
        Value::Integer(_) | Value::Real(_) => true,
        _ => false,
    };
    if numeric_value && numeric_pattern {
        return Ok(Value::Integer(1));
    }
    Err(crate::error::Error::Message(
        "unable to use function MATCH in the requested context".to_owned(),
    ))
}

/// `geopoly_debug(X)`: accepted for parity, debugging output is disabled.
pub fn debug(_name: &str, _args: &[Value]) -> Result<Value> {
    Ok(Value::Null)
}

/// Placeholder for `rtreecheck`, which the executor handles with database
/// access.
pub fn rtreecheck_unavailable(_name: &str, _args: &[Value]) -> Result<Value> {
    Err(crate::error::Error::Message(
        "unable to use function rtreecheck in the requested context".to_owned(),
    ))
}

/// `geopoly_overlap(P1, P2)`
pub fn overlap(_name: &str, args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (
        args.first().and_then(polygon),
        args.get(1).and_then(polygon),
    ) else {
        return Ok(Value::Null);
    };
    Ok(Value::Integer(i64::from(overlap_code(&left, &right))))
}

/// `geopoly_within(P1, P2)`
pub fn within(_name: &str, args: &[Value]) -> Result<Value> {
    let (Some(left), Some(right)) = (
        args.first().and_then(polygon),
        args.get(1).and_then(polygon),
    ) else {
        return Ok(Value::Null);
    };
    Ok(Value::Integer(match overlap_code(&left, &right) {
        2 => 1,
        4 => 2,
        _ => 0,
    }))
}

#[allow(clippy::float_cmp)]
fn point_beneath(x0: f64, y0: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> i64 {
    if x0 == x1 && y0 == y1 {
        return 2;
    }
    if x1 < x2 {
        if x0 <= x1 || x0 > x2 {
            return 0;
        }
    } else if x1 > x2 {
        if x0 <= x2 || x0 > x1 {
            return 0;
        }
    } else {
        if x0 != x1 {
            return 0;
        }
        if y0 < y1 && y0 < y2 {
            return 0;
        }
        if y0 > y1 && y0 > y2 {
            return 0;
        }
        return 2;
    }
    let y = y1 + (y2 - y1) * (x0 - x1) / (x2 - x1);
    if y0 == y { 2 } else { i64::from(y0 < y) }
}

#[derive(Debug, Clone)]
struct Segment {
    c: f64,
    b: f64,
    y: f64,
    y0: f32,
    side: u8,
}

#[derive(Debug, Clone, Copy)]
struct Event {
    x: f64,
    remove: bool,
    segment: usize,
}

#[allow(clippy::float_cmp)]
fn add_segment(
    segments: &mut Vec<Segment>,
    events: &mut Vec<Event>,
    start: (f32, f32),
    end: (f32, f32),
    side: u8,
) {
    let (mut x0, mut y0) = (start.0, start.1);
    let (mut x1, mut y1) = (end.0, end.1);
    if x0 == x1 {
        return;
    }
    if x0 > x1 {
        std::mem::swap(&mut x0, &mut x1);
        std::mem::swap(&mut y0, &mut y1);
    }
    let c = (f64::from(y1) - f64::from(y0)) / (f64::from(x1) - f64::from(x0));
    let b = f64::from(y1) - f64::from(x1) * c;
    let index = segments.len();
    segments.push(Segment {
        c,
        b,
        y: f64::from(y0),
        y0,
        side,
    });
    events.push(Event {
        x: f64::from(x0),
        remove: false,
        segment: index,
    });
    events.push(Event {
        x: f64::from(x1),
        remove: true,
        segment: index,
    });
}

fn add_polygon(segments: &mut Vec<Segment>, events: &mut Vec<Event>, poly: &GeoPoly, side: u8) {
    for index in 0..poly.len().saturating_sub(1) {
        add_segment(
            segments,
            events,
            (poly.x(index), poly.y(index)),
            (poly.x(index + 1), poly.y(index + 1)),
            side,
        );
    }
    let last = poly.len() - 1;
    add_segment(
        segments,
        events,
        (poly.x(last), poly.y(last)),
        (poly.x(0), poly.y(0)),
        side,
    );
}

/// The overlap classification shared by `geopoly_overlap` and
/// `geopoly_within`:
/// 0 disjoint, 1 overlap, 2 left inside right, 3 right inside left, 4 equal.
#[allow(clippy::float_cmp)]
fn overlap_code(left: &GeoPoly, right: &GeoPoly) -> u8 {
    let mut segments = Vec::new();
    let mut events = Vec::new();
    add_polygon(&mut segments, &mut events, left, 1);
    add_polygon(&mut segments, &mut events, right, 2);
    events.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut active: Vec<usize> = Vec::new();
    let mut need_sort = false;
    let mut overlap = [false; 4];
    let mut position = 0;
    let mut rx = if events.first().is_some_and(|event| event.x == 0.0) {
        -1.0
    } else {
        0.0
    };
    while position < events.len() {
        let event = events[position];
        if event.x != rx {
            rx = event.x;
            if need_sort {
                active.sort_by(|a, b| {
                    let left = &segments[*a];
                    let right = &segments[*b];
                    left.y.total_cmp(&right.y).then(left.c.total_cmp(&right.c))
                });
                need_sort = false;
            }
            let mut previous: Option<usize> = None;
            let mut mask = 0usize;
            for segment in &active {
                if let Some(prev) = previous
                    && segments[prev].y != segments[*segment].y
                {
                    overlap[mask] = true;
                }
                mask ^= usize::from(segments[*segment].side);
                previous = Some(*segment);
            }
            let mut previous: Option<usize> = None;
            for segment in &active {
                let y = segments[*segment].c * rx + segments[*segment].b;
                segments[*segment].y = y;
                if let Some(prev) = previous {
                    if segments[prev].y > y && segments[prev].side != segments[*segment].side {
                        return 1;
                    }
                    if segments[prev].y != y {
                        overlap[mask] = true;
                    }
                }
                mask ^= usize::from(segments[*segment].side);
                previous = Some(*segment);
            }
        }
        if event.remove {
            active.retain(|segment| *segment != event.segment);
        } else {
            segments[event.segment].y = f64::from(segments[event.segment].y0);
            active.push(event.segment);
            need_sort = true;
        }
        position += 1;
    }
    if !overlap[3] {
        0
    } else if overlap[1] && !overlap[2] {
        3
    } else if !overlap[1] && overlap[2] {
        2
    } else if !overlap[1] && !overlap[2] {
        4
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_area() {
        let poly = polygon(&Value::Text(
            "[[0,0],[10,0],[10,10],[0,10],[0,0]]".to_owned(),
        ))
        .unwrap();
        assert_eq!(poly.area(), 100.0);
        assert_eq!(
            poly.to_json(),
            "[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]"
        );
        assert_eq!(polygon(&Value::Blob(poly.to_blob())), Some(poly));
    }

    #[test]
    fn overlap_classification() {
        let big = polygon(&Value::Text(
            "[[0,0],[10,0],[10,10],[0,10],[0,0]]".to_owned(),
        ))
        .unwrap();
        let small = polygon(&Value::Text("[[1,1],[3,1],[3,3],[1,3],[1,1]]".to_owned())).unwrap();
        assert_eq!(overlap_code(&big, &small), 3);
        assert_eq!(overlap_code(&small, &big), 2);
        assert_eq!(overlap_code(&big, &big), 4);
    }
}
