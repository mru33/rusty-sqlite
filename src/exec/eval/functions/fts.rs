use crate::{
    error::{Error, Result},
    storage::record::Value,
};

/// FTS auxiliary functions are only valid in MATCH query contexts.
/// Outside that context, SQLite reports them as unusable in the requested context.
pub fn fts_aux_context_error(name: &str, _args: &[Value]) -> Result<Value> {
    Err(Error::Message(format!(
        "unable to use function {name} in the requested context"
    )))
}

/// Minimal `fts3_tokenizer()` support.
///
/// - `fts3_tokenizer(name)` returns NULL for known built-in tokenizers and
///   errors for unknown names, matching SQLite's lookup behavior.
/// - `fts3_tokenizer(name, blob)` is accepted as a no-op stub and returns NULL.
pub fn fts3_tokenizer(_name: &str, args: &[Value]) -> Result<Value> {
    if args.len() == 2 {
        // Registration form: minimal stub (full tokenizer registration not implemented).
        return Ok(Value::Null);
    }
    let Some(arg) = args.first() else {
        return Ok(Value::Null);
    };
    let tokenizer = arg.to_cli_string();
    if is_known_fts3_tokenizer(&tokenizer) {
        Ok(Value::Null)
    } else {
        Err(Error::Message(format!("unknown tokenizer: {tokenizer}")))
    }
}

fn is_known_fts3_tokenizer(name: &str) -> bool {
    matches!(name, "simple" | "porter" | "unicode61")
}
