//! A tool call's arguments, read into typed values.
//!
//! Each tool reads its arguments once, through [`Args`], into its own request
//! type, and its handler reads only that. An argument that is absent, `null`,
//! an empty string or an empty array is not given: some clients send one of
//! those for every optional argument. Only [`Args::text`] takes an empty
//! string as given. Any other value of the wrong type, or out of range, is
//! refused by [`refusal`], which names the argument, what it accepts and
//! what was sent. A name the tool's schema does not list never
//! reaches a reader: `dispatch_tool` refuses it first ([`super::unknown`]).

use std::path::Path;

use serde_json::{Map, Value};
use tilth_core::program::shown;

/// The arguments of one tool call.
pub(super) struct Args<'a> {
    map: Option<&'a Map<String, Value>>,
    /// Every name a reader was asked for, so a test can check that a tool
    /// reads exactly the arguments its schema lists.
    #[cfg(test)]
    asked: std::cell::RefCell<std::collections::BTreeSet<&'static str>>,
}

impl<'a> Args<'a> {
    /// The arguments in `value`: an object, or `null` for none.
    pub(super) fn new(value: &'a Value) -> Result<Self, String> {
        let map = match value {
            Value::Null => None,
            Value::Object(map) => Some(map),
            other => return Err(refusal("arguments", "an object", other)),
        };
        Ok(Self {
            map,
            #[cfg(test)]
            asked: std::cell::RefCell::default(),
        })
    }

    /// The names the readers were asked for so far.
    #[cfg(test)]
    pub(super) fn asked(&self) -> std::collections::BTreeSet<&'static str> {
        self.asked.borrow().clone()
    }

    /// The value of `name`, unless it is not given.
    fn given(&self, name: &'static str) -> Option<&'a Value> {
        #[cfg(test)]
        self.asked.borrow_mut().insert(name);
        match self.map?.get(name)? {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::Array(items) if items.is_empty() => None,
            value => Some(value),
        }
    }

    /// The string `name`.
    pub(super) fn string(&self, name: &'static str) -> Result<Option<&'a str>, String> {
        self.given(name)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| refusal(name, "a string", value))
            })
            .transpose()
    }

    /// The folder `root`, which places the call's relative paths, and is what
    /// a call without a scope looks through. The server cannot see where the
    /// caller stands, so a relative one names no folder. In one that is not
    /// there every tool would find nothing, which reads as a real answer.
    pub(super) fn root(&self) -> Result<Option<&'a Path>, String> {
        let Some(root) = self.string("root")?.map(Path::new) else {
            return Ok(None);
        };
        if !root.is_absolute() {
            return Err(format!(
                "root must be an absolute path, got \"{}\"",
                shown::path(root)
            ));
        }
        if !root.is_dir() {
            return Err(format!(
                "root \"{}\" is not a valid directory. Set \"root\" to an absolute checkout \
                 directory.",
                shown::path(root)
            ));
        }
        Ok(Some(root))
    }

    /// The string `name`, an empty one too: text to write, which may be none.
    pub(super) fn text(&self, name: &'static str) -> Result<Option<&'a str>, String> {
        let empty = || self.map?.get(name)?.as_str();
        Ok(self.string(name)?.or_else(empty))
    }

    /// Whether `name` is given, and is not `default`, its value when absent.
    pub(super) fn sets(&self, name: &'static str, default: &Value) -> bool {
        self.given(name).is_some_and(|value| value != default)
    }

    /// The boolean `name`.
    pub(super) fn boolean(&self, name: &'static str) -> Result<Option<bool>, String> {
        self.given(name)
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| refusal(name, "a boolean", value))
            })
            .transpose()
    }

    /// The whole number `name`, at least `min`. A number with no fraction,
    /// such as `3.0`, is whole.
    pub(super) fn whole_number(&self, name: &'static str, min: u64) -> Result<Option<u64>, String> {
        let Some(value) = self.given(name) else {
            return Ok(None);
        };
        whole_number(value)
            .filter(|&n| n >= min)
            .map(Some)
            .ok_or_else(|| refusal(name, &format!("a whole number of at least {min}"), value))
    }

    /// The array of strings `name`.
    pub(super) fn strings(&self, name: &'static str) -> Result<Option<Vec<&'a str>>, String> {
        self.given(name)
            .map(|value| {
                value
                    .as_array()
                    .and_then(|items| items.iter().map(Value::as_str).collect())
                    .ok_or_else(|| refusal(name, "an array of strings", value))
            })
            .transpose()
    }

    /// The array of objects `name`.
    pub(super) fn objects(&self, name: &'static str) -> Result<Option<&'a [Value]>, String> {
        self.given(name)
            .map(|value| {
                value
                    .as_array()
                    .filter(|items| items.iter().all(Value::is_object))
                    .map(Vec::as_slice)
                    .ok_or_else(|| refusal(name, "an array of objects", value))
            })
            .transpose()
    }

    /// The value of `choices` whose name is the string `name`.
    pub(super) fn one_of<T: Copy>(
        &self,
        name: &'static str,
        choices: &[(&str, T)],
    ) -> Result<Option<T>, String> {
        let Some(value) = self.given(name) else {
            return Ok(None);
        };
        let chosen = value
            .as_str()
            .and_then(|sent| choices.iter().find(|(choice, _)| *choice == sent));
        chosen.map(|&(_, choice)| Some(choice)).ok_or_else(|| {
            let names: Vec<&str> = choices.iter().map(|&(choice, _)| choice).collect();
            refusal(name, &format!("one of {}", names.join(", ")), value)
        })
    }
}

/// `value` as a whole number that fits in a `u64`.
fn whole_number(value: &Value) -> Option<u64> {
    // 2^64, the first whole number past `u64::MAX`.
    const PAST_U64: f64 = 18_446_744_073_709_551_616.0;
    let number = value.as_number()?;
    if let Some(n) = number.as_u64() {
        return Some(n);
    }
    let float = number.as_f64()?;
    if float.fract() != 0.0 || !(0.0..PAST_U64).contains(&float) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "by design: a whole number in 0..2^64 converts exactly"
    )]
    let whole = float as u64;
    Some(whole)
}

/// The refusal of `sent` as the value of `name`, which accepts `accepts`.
/// A long value is cut, so the refusal stays one short line.
pub(super) fn refusal(name: &str, accepts: &str, sent: &Value) -> String {
    const SHOWN: usize = 80;
    let sent = sent.to_string();
    let sent = match sent.char_indices().nth(SHOWN) {
        Some((at, _)) => format!("{}…", &sent[..at]),
        None => sent,
    };
    format!("{name} must be {accepts}, got {sent}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The arguments in `value`.
    fn args(value: &Value) -> Args<'_> {
        Args::new(value).unwrap()
    }

    #[test]
    fn null_empty_and_absent_are_not_given() {
        for value in [
            json!({}),
            json!({ "a": null }),
            json!({ "a": "" }),
            json!({ "a": [] }),
        ] {
            let args = args(&value);
            assert_eq!(args.string("a"), Ok(None), "{value}");
            assert_eq!(args.boolean("a"), Ok(None), "{value}");
            assert_eq!(args.whole_number("a", 1), Ok(None), "{value}");
            assert_eq!(args.strings("a"), Ok(None), "{value}");
            assert_eq!(args.objects("a"), Ok(None), "{value}");
            assert_eq!(args.one_of("a", &[("x", 1)]), Ok(None), "{value}");
        }
        assert_eq!(args(&Value::Null).string("a"), Ok(None));
    }

    #[test]
    fn an_empty_text_is_given() {
        let value = json!({ "empty": "", "x": "x", "null": null, "list": [], "n": 5 });
        let args = args(&value);
        assert_eq!(args.text("empty"), Ok(Some("")));
        assert_eq!(args.text("x"), Ok(Some("x")));
        for name in ["null", "list", "absent"] {
            assert_eq!(args.text(name), Ok(None), "{name}");
        }
        assert_eq!(args.text("n"), Err("n must be a string, got 5".to_string()));
    }

    #[test]
    fn a_default_sets_nothing() {
        let value = json!({ "no": false, "yes": true, "null": null, "empty": "" });
        let args = args(&value);
        assert!(args.sets("yes", &json!(false)));
        assert!(args.sets("no", &json!(null)));
        for name in ["no", "null", "empty", "absent"] {
            assert!(!args.sets(name, &json!(false)), "{name}");
        }
    }

    #[test]
    fn each_reader_takes_its_type() {
        let value = json!({
            "s": "x", "b": false, "n": 3, "f": 3.0, "l": ["x", "y"], "o": [{}], "e": "y",
        });
        let args = args(&value);
        assert_eq!(args.string("s"), Ok(Some("x")));
        assert_eq!(args.boolean("b"), Ok(Some(false)));
        assert_eq!(args.whole_number("n", 3), Ok(Some(3)));
        assert_eq!(args.whole_number("f", 0), Ok(Some(3)));
        assert_eq!(args.strings("l"), Ok(Some(vec!["x", "y"])));
        assert_eq!(
            args.objects("o").map(|o| o.map(<[Value]>::len)),
            Ok(Some(1))
        );
        assert_eq!(args.one_of("e", &[("x", 1), ("y", 2)]), Ok(Some(2)));
    }

    /// Each refusal names the argument, what it accepts and what was sent.
    #[test]
    fn each_reader_refuses_another_type_or_range() {
        let value = json!({
            "s": 5, "b": "yes", "neg": -1, "frac": 2.5, "low": 0, "str": "300",
            "l": [5], "o": ["x"], "e": "z", "huge": 1e30,
        });
        let args = args(&value);
        let rows = [
            (args.string("s").map(|_| ()), "s must be a string, got 5"),
            (
                args.boolean("b").map(|_| ()),
                "b must be a boolean, got \"yes\"",
            ),
            (
                args.whole_number("neg", 0).map(|_| ()),
                "neg must be a whole number of at least 0, got -1",
            ),
            (
                args.whole_number("frac", 0).map(|_| ()),
                "frac must be a whole number of at least 0, got 2.5",
            ),
            (
                args.whole_number("low", 1).map(|_| ()),
                "low must be a whole number of at least 1, got 0",
            ),
            (
                args.whole_number("str", 1).map(|_| ()),
                "str must be a whole number of at least 1, got \"300\"",
            ),
            (
                args.whole_number("huge", 1).map(|_| ()),
                "huge must be a whole number of at least 1, got 1e+30",
            ),
            (
                args.strings("l").map(|_| ()),
                "l must be an array of strings, got [5]",
            ),
            (
                args.objects("o").map(|_| ()),
                "o must be an array of objects, got [\"x\"]",
            ),
            (
                args.one_of("e", &[("x", 1), ("y", 2)]).map(|_| ()),
                "e must be one of x, y, got \"z\"",
            ),
        ];
        for (answer, refusal) in rows {
            assert_eq!(answer, Err(refusal.to_string()));
        }
    }

    #[test]
    fn arguments_must_be_an_object() {
        assert_eq!(
            Args::new(&json!("x")).err(),
            Some("arguments must be an object, got \"x\"".to_string())
        );
    }

    #[test]
    fn a_long_value_is_cut() {
        let long = "x".repeat(200);
        let refusal = refusal("s", "a boolean", &json!(long));
        assert_eq!(
            refusal,
            format!("s must be a boolean, got \"{}…", "x".repeat(79))
        );
    }
}
