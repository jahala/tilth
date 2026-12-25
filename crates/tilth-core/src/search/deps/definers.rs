//! How many other files define a name of the target: the more there are, the
//! less a call by that name alone says of the target.

use std::collections::{HashMap, HashSet};

use super::offers::exported_names;
use super::{Call, Link};
use crate::outline::outline_entries;
use crate::parsed::Parsed;

/// How many other files define each name of the target that any of them does.
pub(super) struct Definers<'a>(HashMap<&'a str, usize>);

impl<'a> Definers<'a> {
    /// Counts `defined`, which holds a name once for each file that defines it.
    pub(super) fn count<'f>(defined: impl Iterator<Item = &'f &'a str>) -> Self
    where
        'a: 'f,
    {
        let mut counts = HashMap::new();
        for name in defined {
            *counts.entry(*name).or_default() += 1;
        }
        Self(counts)
    }

    /// How many define the rarest name of `calls` that only their name ties to
    /// the target. 0 when there are none.
    pub(super) fn of_rarest(&self, calls: &[Call]) -> usize {
        let by_name = calls.iter().filter(|call| call.link == Link::ByName);
        let counts = by_name.map(|call| self.0.get(&*call.name).copied().unwrap_or(0));
        counts.min().unwrap_or(0)
    }
}

/// Which of `names` the file `parsed` defines for others, each once.
pub(super) fn defined_in<'a>(parsed: &Parsed, names: &'a HashSet<String>) -> Vec<&'a str> {
    let entries = outline_entries(parsed);
    let defined = exported_names(&entries, &[], parsed.lang()).into_iter();
    defined
        .filter_map(|name| names.get(name).map(String::as_str))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::analyze_deps;
    use super::super::tests::write;
    use crate::bloom::BloomFilterCache;
    use crate::search::walk::WalkConfig;

    /// `new` was as good a tie as `settle`, so the callers of `settle` were
    /// anywhere among all the callers of any `new`.
    #[test]
    fn a_dependent_by_a_rarer_name_comes_first() {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, text) in [
            (
                "till/till.rs",
                "pub struct Till;\nimpl Till {\n    pub fn new() -> Self { Till }\n    \
                 pub fn close(&self) {}\n    pub fn settle(&self) {}\n}\n",
            ),
            // Beside the target, but by a name two other files define.
            ("till/beside.rs", "fn a() { Door::new(); }\n"),
            // Its own `new` is a member, and it calls the target's too.
            (
                "a/door.rs",
                "struct Door;\nimpl Door { fn new() {} fn close() {} }\nfn a() { b.new(); }\n",
            ),
            ("a/gate.rs", "struct Gate;\nimpl Gate { fn new() {} }\n"),
            ("b/close.rs", "fn a() { door.close(); Door::new(); }\n"),
            ("b/settle.rs", "fn a() { till.settle(); Door::new(); }\n"),
            (
                "b/uses.rs",
                "use crate::till::Till;\nfn a() { Till::new(); }\n",
            ),
            ("src/lib.rs", "#[path = \"../till/till.rs\"]\nmod till;\n"),
        ] {
            write(tmp.path(), rel, text);
        }
        let target = tmp.path().join("till/till.rs");
        let bloom = BloomFilterCache::new();
        let result = analyze_deps(&target, tmp.path(), &bloom, WalkConfig::default()).unwrap();
        let used_by: Vec<(&str, usize)> = result
            .used_by
            .iter()
            .map(|d| {
                (
                    d.path.file_name().unwrap().to_str().unwrap(),
                    d.other_definers,
                )
            })
            .collect();
        assert_eq!(
            used_by,
            [
                ("lib.rs", 0),
                ("settle.rs", 0),
                ("close.rs", 1),
                ("beside.rs", 2),
                ("door.rs", 2),
                ("uses.rs", 2),
            ]
        );
    }
}
