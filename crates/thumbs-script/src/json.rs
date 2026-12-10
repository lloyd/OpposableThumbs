//! JSON across the script boundary.  A JSON integer arrives as a Lantern
//! integer; one past 64 bits arrives as its digits in a string, which keeps
//! ids exact.  A table is an array when it carries the array metatable (what
//! `json.array` and decoding give it) or its keys are exactly 1..n.

use lantern::{Error, Value, Vm};
use serde_json::{Map, Number, Value as Json};

/// Deeper than any real payload, and shallow enough to catch a cycle quickly.
const MAX_DEPTH: usize = 100;

/// What a script's VM knows besides Lantern's own state.
pub struct State {
    /// Why the run must stop, or 0 to go on (`crate::Stop`).
    pub stop: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// The metatable that marks a table as a JSON array.
    pub array_mt: Value,
}

pub fn to_json(vm: &mut Vm<State>, v: Value) -> Result<Json, String> {
    encode(vm, v, 0)
}

fn encode(vm: &mut Vm<State>, v: Value, depth: usize) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err("nested too deeply, or a table contains itself".into());
    }
    if v.is_nil() {
        return Ok(Json::Null);
    }
    if let Some(b) = v.as_bool() {
        return Ok(Json::Bool(b));
    }
    if let Some(i) = v.is_integer().then(|| vm.to_int(v)).flatten() {
        return Ok(Json::Number(i.into()));
    }
    if v.is_float() {
        return Number::from_f64(v.as_float())
            .map(Json::Number)
            .ok_or_else(|| "NaN and infinity have no JSON form".into());
    }
    if v.is_str() {
        let b = vm.str_bytes(v).unwrap_or_default();
        return std::str::from_utf8(b)
            .map(|s| Json::String(s.to_string()))
            .map_err(|_| "a string that isn't UTF-8 has no JSON form".into());
    }
    if !v.is_table() {
        return Err(format!("a {} has no JSON form", v.type_name()));
    }
    let mut entries = Vec::new();
    let mut k = Value::NIL;
    while let Some((key, val)) = vm.next(v, k).map_err(|e| e.message().to_string())? {
        entries.push((key, val));
        k = key;
    }
    let n = entries.len() as i64;
    let marked = vm.metatable(v) == vm.host().array_mt;
    let dense = n > 0
        && entries.iter().all(|(key, _)| {
            key.is_integer() && vm.to_int(*key).is_some_and(|i| (1..=n).contains(&i))
        });
    if marked || dense {
        let mut out = vec![Json::Null; entries.len()];
        for (key, val) in entries {
            let i = key
                .is_integer()
                .then(|| vm.to_int(key))
                .flatten()
                .filter(|i| (1..=n).contains(i));
            let Some(i) = i else {
                return Err("an array with keys other than 1..n has no JSON form".into());
            };
            out[(i - 1) as usize] = encode(vm, val, depth + 1)?;
        }
        return Ok(Json::Array(out));
    }
    let mut obj = Map::new();
    for (key, val) in entries {
        if !key.is_str() {
            return Err(format!(
                "an object key must be a string, not a {}",
                key.type_name()
            ));
        }
        let name = encode(vm, key, depth + 1)?;
        let Json::String(name) = name else {
            unreachable!()
        };
        obj.insert(name, encode(vm, val, depth + 1)?);
    }
    Ok(Json::Object(obj))
}

/// Builds the script's value for `j`, charging fuel for what it builds.
pub fn from_json(vm: &mut Vm<State>, j: &Json) -> Result<Value, Error> {
    decode(vm, j, 0)
}

fn decode(vm: &mut Vm<State>, j: &Json, depth: usize) -> Result<Value, Error> {
    if depth > MAX_DEPTH {
        return Err(vm.error_msg("JSON nested too deeply"));
    }
    Ok(match j {
        Json::Null => Value::NIL,
        Json::Bool(b) => Value::bool(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => vm.int(i),
            None if n.is_u64() => vm.new_str(n.to_string().as_bytes())?,
            None => Value::float(n.as_f64().unwrap_or(f64::NAN)),
        },
        Json::String(s) => vm.new_str(s.as_bytes())?,
        Json::Array(items) => {
            vm.charge(items.len() as u64)?;
            let t = vm.new_table_with(items.len(), 0);
            vm.pin(t);
            let mt = vm.host().array_mt;
            vm.set_metatable(t, mt);
            let r = (|| {
                for (i, item) in items.iter().enumerate() {
                    let v = decode(vm, item, depth + 1)?;
                    let k = vm.int(i as i64 + 1);
                    vm.raw_set(t, k, v)?;
                }
                Ok(t)
            })();
            vm.unpin(t);
            r?
        }
        Json::Object(map) => {
            vm.charge(map.len() as u64)?;
            let t = vm.new_table_with(0, map.len());
            vm.pin(t);
            let r = (|| {
                for (k, item) in map {
                    let key = vm.new_str(k.as_bytes())?;
                    vm.pin(key);
                    let v = decode(vm, item, depth + 1);
                    vm.unpin(key);
                    vm.raw_set(t, key, v?)?;
                }
                Ok(t)
            })();
            vm.unpin(t);
            r?
        }
    })
}
