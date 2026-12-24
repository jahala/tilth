//! Pinned answers of `tilth_deps`, whole and at budgets that cut each kind of
//! thing a budget takes, and of the CLI's deps, on a small Python checkout.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};
use tilth_core::program::canonical;
use tilth_core::{BloomFilterCache, WalkConfig};

use super::{assert_pinned, tool_answer, write_files};
use crate::deps::{self, print::print};
use crate::scope;

const CART: &str = "shop/cart.py";
const LABELS: &str = "shop/labels.py";

/// Every pinned deps call: what it reaches, and the call's arguments. The
/// cart at falling budgets, from all but a few rows down to the floor.
fn pins() -> Vec<(&'static str, Value)> {
    let cart = |budget: u64| json!({"path": CART, "budget": budget});
    vec![
        ("level0_budget390", cart(390)),
        ("level1_budget280", cart(280)),
        ("level2_budget200", cart(200)),
        ("level3_budget180", cart(180)),
        ("level4_budget150", cart(150)),
        ("level5_budget60", cart(60)),
        ("skipped", json!({"path": "shop/stock.py"})),
        (
            "scope_warning",
            json!({"path": "shop/stock.py", "scope": "shpo"}),
        ),
        ("one_file", json!({"path": LABELS})),
        ("one_file_full", json!({"path": LABELS, "full": true})),
    ]
}

pub(super) fn names() -> impl Iterator<Item = String> {
    pins()
        .into_iter()
        .map(|(what, _)| format!("deps_{what}"))
        .chain(["deps_cli".to_owned()])
}

/// A shop whose cart imports two local modules, the standard library and
/// six external packages, and defines more names than the call search takes;
/// five views and three tests import it. A file over the size limit imports
/// the stock. The labels use thirty names of one module, and fourteen
/// functions of one file use the labels.
fn checkout(root: &Path) {
    let mut cart = String::from(
        "import json\nimport os\n\n\
         import attrs\nimport boto3\nimport click\nimport flask\nimport numpy\nimport requests\n\n\
         from shop.money import Price, round_cents\nfrom shop.stock import reserve\n\n\n\
         def add_item(cart, sku):\n    reserve(sku)\n    return cart + [sku]\n\n\n\
         def total(cart):\n    return round_cents(sum(Price(s).cents for s in cart))\n",
    );
    for i in 0..28 {
        write!(
            cart,
            "\n\ndef checkout_step_{i:02}(cart):\n    return json.dumps(cart) + os.sep\n"
        )
        .unwrap();
    }
    write_files(
        root,
        &[
            (CART, cart.as_bytes()),
            (
                "shop/money.py",
                b"class Price:\n    def __init__(self, sku):\n        self.cents = len(sku)\n\n\n\
                  def round_cents(cents):\n    return cents\n",
            ),
            ("shop/stock.py", b"def reserve(sku):\n    return sku\n"),
            ("shop/__init__.py", b""),
            ("shop/views/__init__.py", b""),
        ],
    );
    for i in 0..5 {
        let view = format!(
            "from shop.cart import add_item, total\n\n\n\
             def show_{i}(cart):\n    return total(cart)\n\n\n\
             def buy_{i}(cart, sku):\n    return add_item(cart, sku)\n"
        );
        write_files(
            root,
            &[(&format!("shop/views/page_{i}.py"), view.as_bytes())],
        );
    }
    for i in 0..3 {
        let test = format!(
            "from shop.cart import add_item\n\n\n\
             def test_add_{i}():\n    assert add_item([], \"a\") == [\"a\"]\n"
        );
        write_files(
            root,
            &[(&format!("tests/test_cart_{i}.py"), test.as_bytes())],
        );
    }
    let words: Vec<String> = (0..30).map(|i| format!("WORD_{i:02}")).collect();
    let labels = format!(
        "from shop.words import *\n\n\n\
         def label(sku):\n    return sku.join([{}])\n\n\n\
         def blank_label():\n    return \"\"\n",
        words.join(", ")
    );
    let mut printer = String::from("from shop.labels import blank_label, label\n");
    for i in 0..14 {
        let last = if i < 12 {
            "label(sku)"
        } else {
            "blank_label()"
        };
        write!(
            printer,
            "\n\ndef print_{i:02}(sku):\n    first = label(sku)\n    return first + label(sku) + {last}\n"
        )
        .unwrap();
    }
    write_files(
        root,
        &[
            (
                "shop/words.py",
                (words.join(" = \"\"\n") + " = \"\"\n").as_bytes(),
            ),
            (LABELS, labels.as_bytes()),
            ("shop/printer.py", printer.as_bytes()),
        ],
    );
    let limit = usize::try_from(tilth_core::program::source::MAX_FILE_SIZE).unwrap();
    let big = format!(
        "from shop.stock import reserve\n{}",
        "# a line that pads the file past the size limit\n".repeat(limit / 40)
    );
    write_files(root, &[("big.py", big.as_bytes())]);
}

#[test]
fn deps_answers_match_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    checkout(&root);
    let cli = deps::deps(
        &request(&root, CART, false),
        &BloomFilterCache::new(),
        WalkConfig::default(),
    )
    .unwrap();
    assert_pinned(
        pins()
            .into_iter()
            .map(|(what, mut args)| {
                args["root"] = json!(root);
                (
                    format!("deps_{what}"),
                    tool_answer("tilth_deps", &args, &root, false),
                )
            })
            .chain([("deps_cli".to_owned(), cli)]),
    );
}

/// The question the CLI asks about `path` in the checkout at `root`, with
/// no budget.
fn request(root: &Path, path: &str, full: bool) -> deps::Request {
    deps::Request {
        path: root.join(path),
        scope: root.to_path_buf(),
        fallback: None,
        full,
        budget: None,
    }
}

/// An answer prints the same text, whole and cut, after the checkout it was
/// read from is deleted: the printer reads nothing.
#[test]
fn a_deps_answer_prints_the_same_after_its_checkout_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical::path(dir.path()).unwrap();
    checkout(&root);
    let walk = WalkConfig::default();
    let (_, fallback) = scope::mcp(Some("shpo"), Some(&root), None, walk).unwrap();
    let answers: Vec<deps::Answer> = [(CART, false), (CART, true), ("shop/stock.py", false)]
        .into_iter()
        .map(|(path, full)| {
            deps::answer(&request(&root, path, full), &BloomFilterCache::new(), walk).unwrap()
        })
        .collect();
    let print_all = || -> Vec<String> {
        let budgets = [u64::MAX, 60, 150, 180, 200, 280, 390];
        let prints = answers
            .iter()
            .flat_map(|answer| budgets.map(|budget| print(answer, fallback.as_ref(), budget)));
        prints.collect()
    };
    let before = print_all();
    for read in [
        "## Used by (tests)",
        "was not searched: big.py",
        "scope \"shpo\"",
    ] {
        assert!(
            before.iter().any(|text| text.contains(read)),
            "no answer holds {read:?}"
        );
    }
    dir.close().unwrap();
    assert!(!root.exists());
    assert_eq!(print_all(), before);
}
