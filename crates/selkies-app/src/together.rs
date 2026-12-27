/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What is written to a file that another running client writes too.
//!
//! Each reads the file as it starts and writes all of it whenever something changes. So what is in the
//! file by then is looked at first ([`merged`]): what this client changed since it last wrote is its
//! own, and all else is as the other left it.

use serde_json::{Map, Value};

/// What tells one entry of a list from the others: its `id`, or all of it.
fn id(entry: &Value) -> &Value {
    entry.get("id").unwrap_or(entry)
}

fn find<'a>(entries: &'a [Value], like: &Value) -> Option<&'a Value> {
    entries.iter().find(|entry| id(entry) == id(like))
}

/// `ours`, which was `before` once, with what others made of that in `theirs`. Where both changed one
/// thing it is ours.
pub fn merged(before: &Value, ours: &Value, theirs: &Value) -> Value {
    if ours == before {
        return theirs.clone();
    }
    match (before, ours, theirs) {
        (Value::Object(before), Value::Object(ours), Value::Object(theirs)) => {
            Value::Object(fields(before, ours, theirs))
        }
        (Value::Array(before), Value::Array(ours), Value::Array(theirs)) => {
            Value::Array(entries(before, ours, theirs))
        }
        _ => ours.clone(),
    }
}

/// One entry of each: `None` where it is not there, or is no more.
fn one(before: Option<&Value>, ours: Option<&Value>, theirs: Option<&Value>) -> Option<Value> {
    match (before, ours, theirs) {
        (before, ours, theirs) if ours == before => theirs.cloned(),
        (Some(before), Some(ours), Some(theirs)) => Some(merged(before, ours, theirs)),
        (_, ours, _) => ours.cloned(),
    }
}

fn fields(
    before: &Map<String, Value>,
    ours: &Map<String, Value>,
    theirs: &Map<String, Value>,
) -> Map<String, Value> {
    let added = theirs.keys().filter(|key| !ours.contains_key(*key));
    let all = ours.keys().chain(added);
    all.filter_map(|key| {
        let value = one(before.get(key), ours.get(key), theirs.get(key))?;
        Some((key.clone(), value))
    })
    .collect()
}

fn entries(before: &[Value], ours: &[Value], theirs: &[Value]) -> Vec<Value> {
    let added = theirs.iter().filter(|entry| find(ours, entry).is_none());
    let all = ours.iter().chain(added);
    all.filter_map(|entry| one(find(before, entry), find(ours, entry), find(theirs, entry)))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn each_keeps_what_it_changed_and_takes_what_the_other_did() {
        let host = |id: &str, name: &str| json!({"id": id, "name": name});
        let before = json!({
            "dark": true, "picks": {"crf": 20, "fps": 60}, "left_out": ["a", "b"],
            "hosts": [host("1", "one"), host("2", "two"), host("3", "three")],
        });
        // This one renamed a host, forgot another, and added one.
        let ours = json!({
            "dark": true, "picks": {"crf": 30, "fps": 60}, "left_out": ["b"],
            "hosts": [host("1", "uno"), host("3", "three"), host("4", "four")],
        });
        // The other did so too, and changed a pick and the look.
        let theirs = json!({
            "dark": false, "picks": {"crf": 20, "fps": 30, "gop": 1}, "left_out": ["a", "b", "c"],
            "hosts": [host("1", "one"), host("2", "two"), host("5", "five")],
        });
        assert_eq!(
            merged(&before, &ours, &theirs),
            json!({
                "dark": false, "picks": {"crf": 30, "fps": 30, "gop": 1}, "left_out": ["b", "c"],
                "hosts": [host("1", "uno"), host("4", "four"), host("5", "five")],
            })
        );
        assert_eq!(merged(&before, &ours, &before), ours, "nobody else wrote");
        assert_eq!(merged(&before, &before, &theirs), theirs);
        assert_eq!(merged(&Value::Null, &ours, &theirs)["dark"], json!(true));
    }
}
