//! `rtreedepth()` and `rtreenode()`: human-readable R-tree node inspection.

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

use super::geopoly::format_g;

/// `rtreedepth(data)`
pub fn rtreedepth(_name: &str, args: &[Value]) -> Result<Value> {
    match args.first() {
        Some(Value::Blob(bytes)) if bytes.len() >= 2 => {
            Ok(Value::Integer(i64::from(u16::from_be_bytes([
                bytes[0], bytes[1],
            ]))))
        }
        _ => Err(Error::Message(
            "Invalid argument to rtreedepth()".to_owned(),
        )),
    }
}

/// `rtreenode(nDim, data)`
pub fn rtreenode(_name: &str, args: &[Value]) -> Result<Value> {
    let dims = match args.first() {
        Some(value) => crate::exec::eval::numeric(value).map_or(0, |number| number.to_i64()),
        None => 0,
    };
    if !(1..=5).contains(&dims) {
        return Ok(Value::Null);
    }
    let bytes: &[u8] = match args.get(1) {
        Some(Value::Blob(bytes)) => bytes.as_slice(),
        // sqlite3_value_blob() coerces non-NULL values; text is the
        // meaningful case here because it can carry arbitrary node bytes.
        Some(Value::Text(text)) => text.as_bytes(),
        _ => return Ok(Value::Null),
    };
    if bytes.len() < 4 {
        return Ok(Value::Null);
    }
    let dims = dims as usize;
    let count = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    let cell_size = 8 + 4 * dims * 2;
    if bytes.len() < 4 + count * cell_size {
        return Ok(Value::Null);
    }
    let mut out = String::new();
    for index in 0..count {
        if index > 0 {
            out.push(' ');
        }
        let offset = 4 + index * cell_size;
        let rowid = i64::from_be_bytes(
            bytes[offset..offset + 8]
                .try_into()
                .expect("rowid is 8 bytes"),
        );
        out.push('{');
        out.push_str(&rowid.to_string());
        for coord in 0..dims * 2 {
            let at = offset + 8 + coord * 4;
            let bits = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
            out.push(' ');
            out.push_str(&format_g(f64::from(f32::from_bits(bits))));
        }
        out.push('}');
    }
    Ok(Value::Text(out))
}
