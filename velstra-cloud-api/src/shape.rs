//! Whether a document has the shape its type has.
//!
//! A type reads more than one spelling of the same thing: a struct is also read
//! from a list of its fields in order, and a word also from an object around it.
//! The rules of this API ask for a field by its name and for a word as a word.
//! So the one shape the type itself writes is the one that is taken.

use serde_json::Value;

use crate::error::{ApiError, ApiResult};

/// The first place in `sent` that has another shape than the type writes there.
pub(crate) struct Misshapen {
    /// From the top of what was sent, as in `rules[0].ports`.
    path: String,
    says: String,
}

impl Misshapen {
    pub(crate) fn refused(self, under: &str) -> ApiError {
        let path = match self.path.as_str() {
            "" => under.to_string(),
            path => format!("{under}.{path}"),
        };
        // Said as the client spells it.
        let path = velstra_cloud_wire::to_camel(&path);
        ApiError::invalid(format!("{path} {}", self.says)).at(path)
    }
}

/// Refuse what is there and is not an object. What is absent is fine.
pub(crate) fn an_object(value: Option<&Value>, path: &str) -> ApiResult<()> {
    match value {
        None | Some(Value::Object(_)) => Ok(()),
        Some(other) => Err(Misshapen {
            path: String::new(),
            says: sentence(&Value::Object(Default::default()), other),
        }
        .refused(path)),
    }
}

/// Compare what was sent with what the type wrote back after reading it.
///
/// `null` is no shape of its own: it takes a field away. A field that is not
/// written back is empty or unknown; `check_known` answers for those.
pub(crate) fn misshapen(sent: &Value, written: &Value) -> Option<Misshapen> {
    at(sent, written, String::new())
}

fn at(sent: &Value, written: &Value, path: String) -> Option<Misshapen> {
    match (sent, written) {
        (Value::Null, _) => None,
        (Value::Object(sent), Value::Object(written)) => sent.iter().find_map(|(key, value)| {
            let written = written.get(key)?;
            at(value, written, within(&path, key))
        }),
        (Value::Array(sent), Value::Array(written)) => {
            sent.iter().enumerate().find_map(|(i, value)| {
                // A set leaves out what it was told twice. Its members are of
                // one kind, so any of them says what each should look like.
                let written = written.get(i).or(written.last())?;
                at(value, written, format!("{path}[{i}]"))
            })
        }
        (sent, written) if std::mem::discriminant(sent) == std::mem::discriminant(written) => None,
        (sent, written) => Some(Misshapen {
            path,
            says: sentence(written, sent),
        }),
    }
}

fn within(path: &str, key: &str) -> String {
    match path {
        "" => key.to_string(),
        path => format!("{path}.{key}"),
    }
}

fn sentence(wanted: &Value, sent: &Value) -> String {
    format!(
        "is {}, and what was sent is {}",
        called(wanted),
        called(sent)
    )
}

fn called(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object with named fields",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn path(sent: Value, written: Value) -> Option<String> {
        misshapen(&sent, &written).map(|m| m.path)
    }

    #[test]
    fn the_shape_the_type_writes_is_the_one_that_fits() {
        let written = json!({ "a": { "b": [ { "c": "x" }, { "c": "y" } ] }, "n": 1.0 });
        assert_eq!(path(written.clone(), written.clone()), None);
        assert_eq!(path(json!({ "n": 1, "a": null }), written.clone()), None);
        assert_eq!(
            path(
                json!({ "a": { "b": [{ "c": "x" }, ["y"]] } }),
                written.clone()
            ),
            Some("a.b[1]".into())
        );
        assert_eq!(
            path(
                json!({ "a": { "b": [{ "c": { "x": null } }] } }),
                written.clone()
            ),
            Some("a.b[0].c".into())
        );
        assert_eq!(path(json!([]), written), Some(String::new()));
    }

    #[test]
    fn a_member_a_set_left_out_is_judged_like_the_others() {
        let written = json!(["a"]);
        assert_eq!(path(json!(["a", "a"]), written.clone()), None);
        assert_eq!(
            path(json!(["a", { "a": null }]), written),
            Some("[1]".into())
        );
    }
}
