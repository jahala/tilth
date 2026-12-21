//! Pinned answers of `tilth_deps` at the budgets that land on each level of
//! its degrader, and of the CLI's deps, on a small Python checkout.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};
use tilth_core::{canonical, WalkConfig};

use super::{assert_pinned, tool_answer, write_files};

const CART: &str = "shop/cart.py";

/// Every pinned deps call: what it reaches, and the call's arguments. The
/// cart at each level of the degrader, from all but the tests down to the
/// header alone; two show a fault #585 names, so the pull request that fixes
/// it changes them.
fn pins() -> Vec<(&'static str, Value)> {
    let cart = |budget: u64| json!({"path": CART, "budget": budget});
    vec![
        // Fault: the test rows go all at once, though one would fit.
        ("level0_budget390", cart(390)),
        ("level1_budget280", cart(280)),
        ("level2_budget200", cart(200)),
        ("level3_budget180", cart(180)),
        // Fault: the note on the names the call search left out is gone,
        // so the header's count of dependents reads as complete.
        ("level4_budget150", cart(150)),
        ("level5_budget60", cart(60)),
        ("skipped", json!({"path": "shop/stock.py"})),
        (
            "scope_warning",
            json!({"path": "shop/stock.py", "scope": "shpo"}),
        ),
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
/// the stock.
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
    let limit = usize::try_from(tilth_core::source::MAX_FILE_SIZE).unwrap();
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
    let cli = crate::run_deps(&root.join(CART), &root, None, false, WalkConfig::default()).unwrap();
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
