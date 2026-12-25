//! Every way a language writes a call is a call site.

use std::collections::BTreeMap;

use super::tests::{caller_labels, labels};

/// Ruby calls a method without parentheses: `subtotal + tax`,
/// `compute_tax subtotal`. The grammar reads such a call as a bare
/// `identifier`, the same node as a local variable, so only Ruby's own
/// rule tells them apart: a name is a local after something in its scope
/// binds it (an assignment, a parameter, a pattern), and a method call
/// everywhere else (#376).
#[test]
fn ruby_calls_without_parentheses_are_call_sites() {
    let ruby = "class Order\n  def subtotal\n    10\n  end\n\n  \
                def total\n    subtotal + tax\n  end\n\n  \
                def tax\n    compute_tax subtotal\n  end\n\n  \
                def compute_tax(subtotal)\n    subtotal * 0.2\n  end\n\n  \
                def late\n    subtotal\n    subtotal = 1\n    subtotal\n  end\n\n  \
                def each_tax(lines)\n    lines.map { |subtotal| subtotal }\n    \
                lines.each { tax }\n  end\n\n  \
                def matched(order)\n    case order\n    in {subtotal:} then subtotal\n    \
                end\n  end\nend\n";
    for (target, want) in [
        (
            "subtotal",
            &[(7, "Order.total"), (11, "Order.tax"), (19, "Order.late")][..],
        ),
        ("tax", &[(7, "Order.total"), (26, "Order.each_tax")]),
        ("compute_tax", &[(11, "Order.tax")]),
    ] {
        assert_eq!(
            caller_labels("order.rb", ruby, target),
            labels(want),
            "{target}"
        );
    }
}

/// Each row is one way C++ writes a call: `(form, target, line, label)`.
/// A call through a type or namespace (`Ledger::forge()`, at any depth)
/// and a call to a template (`tally<int>(4)`) name the function as
/// plainly as a free call does (#439).
#[test]
fn cpp_calls_in_every_written_form_are_call_sites() {
    let cpp = "struct Ledger {\n\
               \x20 static Ledger forge();\n\
               \x20 int settle() const;\n\
               \x20 int twice() const;\n\
               };\n\
               int tally(int n);\n\
               int Ledger::twice() const {\n\
               \x20 int a = this->settle();\n\
               \x20 return a + settle();\n\
               }\n\
               int main() {\n\
               \x20 Ledger book = Ledger::forge();\n\
               \x20 Ledger *p = &book;\n\
               \x20 int n = tally(1);\n\
               \x20 n += book.settle();\n\
               \x20 n += p->settle();\n\
               \x20 n += ::tally(2);\n\
               \x20 n += acct::books::tally(3);\n\
               \x20 n += tally<int>(4);\n\
               \x20 n += book.template settle<int>();\n\
               \x20 Ledger copy = Ledger::template forge<int>();\n\
               \x20 return n + Ledger().settle();\n\
               }\n";
    assert_call_forms(
        "ledger.cpp",
        cpp,
        &[
            ("through this", "settle", 8, "Ledger.twice"),
            ("bare name in a method", "settle", 9, "Ledger.twice"),
            ("through the type", "forge", 12, "main"),
            ("free", "tally", 14, "main"),
            ("through a value", "settle", 15, "main"),
            ("through a pointer", "settle", 16, "main"),
            ("global scope", "tally", 17, "main"),
            ("nested namespace", "tally", 18, "main"),
            ("template", "tally", 19, "main"),
            ("dependent template method", "settle", 20, "main"),
            ("dependent template through the type", "forge", 21, "main"),
            ("constructor", "Ledger", 22, "main"),
            ("through a returned value", "settle", 22, "main"),
        ],
    );
}

/// Each row is one way Swift writes a call: `(form, target, line, label)`.
/// The grammar gives a call a lower precedence than a binary operator, so
/// `tally(2) + book.settle()` parses as `(tally(2) + book.settle)()`: the
/// name before the `(` is still what is called, however deep in the
/// operator expression it sits (#439).
#[test]
fn swift_calls_in_every_written_form_are_call_sites() {
    let swift = "struct Ledger {\n\
                 \x20   static func forge() -> Ledger { return Ledger() }\n\
                 \x20   func settle() -> Int { return 0 }\n\
                 \x20   func twice() -> Int {\n\
                 \x20       let a = self.settle()\n\
                 \x20       return a + settle()\n\
                 \x20   }\n\
                 }\n\
                 func tally(_ n: Int) -> Int { return n + 1 }\n\
                 func run() -> Int {\n\
                 \x20   let book = Ledger.forge()\n\
                 \x20   var n = tally(1)\n\
                 \x20   n += book.settle()\n\
                 \x20   n = tally(2) + book.settle()\n\
                 \x20   n = n + 2 * book.settle()\n\
                 \x20   let other: Ledger = .forge()\n\
                 \x20   return n\n\
                 }\n";
    assert_call_forms(
        "Ledger.swift",
        swift,
        &[
            ("constructor", "Ledger", 2, "Ledger.forge"),
            ("through self", "settle", 5, "Ledger.twice"),
            ("bare name after an operator", "settle", 6, "Ledger.twice"),
            ("through the type", "forge", 11, "run"),
            ("free", "tally", 12, "run"),
            ("through a value", "settle", 13, "run"),
            ("free before an operator", "tally", 14, "run"),
            ("through a value after an operator", "settle", 14, "run"),
            ("through a value two operators deep", "settle", 15, "run"),
            ("implicit member", "forge", 16, "run"),
        ],
    );
}

/// Each row is one way Rust writes a call: `(form, target, line, label)`.
/// A turbofish (`fzz::<u8>()`) wraps the called path in a
/// `generic_function`, and the call names the function as plainly as a
/// call without type arguments does (#444). A turbofish that is not
/// called (`let f = fzz::<u8>;`) is a function value, not a call site.
#[test]
fn rust_calls_in_every_written_form_are_call_sites() {
    let rust = "pub fn fzz<T>() {}\n\
                pub struct L;\n\
                impl L {\n\
                \x20   pub fn gzz<T>(&self) {}\n\
                \x20   pub fn make<T>() -> L { L }\n\
                \x20   fn twice(&self) {\n\
                \x20       self.gzz::<u8>();\n\
                \x20       Self::make::<u8>();\n\
                \x20   }\n\
                }\n\
                fn main() {\n\
                \x20   fzz::<()>();\n\
                \x20   fzz::<u8>();\n\
                \x20   let b = L::make::<u8>();\n\
                \x20   b.gzz::<u8>();\n\
                \x20   crate::fzz::<u8>();\n\
                \x20   b.gzz();\n\
                \x20   L::make();\n\
                \x20   let f = fzz::<u8>;\n\
                }\n";
    assert_call_forms(
        "lib.rs",
        rust,
        &[
            ("turbofish through self", "gzz", 7, "L.twice"),
            ("turbofish through Self", "make", 8, "L.twice"),
            ("free, unit type argument", "fzz", 12, "main"),
            ("free turbofish", "fzz", 13, "main"),
            ("turbofish through the type", "make", 14, "main"),
            ("turbofish through a value", "gzz", 15, "main"),
            ("turbofish through a path", "fzz", 16, "main"),
            ("through a value", "gzz", 17, "main"),
            ("through the type", "make", 18, "main"),
        ],
    );
}

/// Each row is one way Go writes a call: `(form, target, line, label)`.
/// One type argument that could be an expression (`fzz[int]`, `fzz[*T]`)
/// parses as an index; with one argument after it (`fzz[int](1)`) the
/// whole call parses as a conversion to a generic type. Either way the
/// call names the function (#444). An index that cannot be a type
/// (`fns[0]()`) calls an element, not `fns`, and a generic function that
/// is not called (`f := fzz[int]`) is a value.
#[test]
fn go_calls_in_every_written_form_are_call_sites() {
    let go = "package main\n\
              \n\
              import \"example.com/pkg\"\n\
              \n\
              func fzz[T any](xs ...T) {}\n\
              \n\
              func main() {\n\
              \tfzz(1)\n\
              \tfzz[int]()\n\
              \tfzz[int](1)\n\
              \tfzz[int](1, 2)\n\
              \tfzz[*int]()\n\
              \tfzz[pkg.T]()\n\
              \tpkg.Fzz(1)\n\
              \tpkg.Fzz[int]()\n\
              \tpkg.Fzz[int](1)\n\
              \tfns := []func(){}\n\
              \tfns[0]()\n\
              \tf := fzz[int]\n\
              }\n";
    assert_call_forms(
        "main.go",
        go,
        &[
            ("free", "fzz", 8, "main"),
            ("type argument as an index", "fzz", 9, "main"),
            ("type argument, one argument", "fzz", 10, "main"),
            ("type argument, two arguments", "fzz", 11, "main"),
            ("pointer type argument", "fzz", 12, "main"),
            ("qualified type argument", "fzz", 13, "main"),
            ("through a package", "Fzz", 14, "main"),
            ("type argument through a package", "Fzz", 15, "main"),
            (
                "type argument through a package, one argument",
                "Fzz",
                16,
                "main",
            ),
        ],
    );
    assert_eq!(caller_labels("main.go", go, "fns"), labels(&[]));
}

/// Each row is one way C# writes a call: `(form, target, line, label)`.
/// Type arguments wrap the name in a `generic_name`, and a
/// null-conditional call (`book?.Gzz()`) reaches its name through a
/// `member_binding_expression`; each still names the method (#444). A
/// method group (`System.Action f = Gzz;`) is a value, not a call site.
#[test]
fn csharp_calls_in_every_written_form_are_call_sites() {
    let csharp = "class L {\n\
                  \x20   public L Next;\n\
                  \x20   public void Fzz<T>() {}\n\
                  \x20   public void Gzz() {}\n\
                  \x20   public static void Make<T>() {}\n\
                  \x20   void Run(L book) {\n\
                  \x20       Fzz<int>();\n\
                  \x20       book.Fzz<int>();\n\
                  \x20       book?.Gzz();\n\
                  \x20       book?.Fzz<int>();\n\
                  \x20       book?.Next?.Gzz();\n\
                  \x20       book?.Next.Gzz();\n\
                  \x20       book.Gzz();\n\
                  \x20       Gzz();\n\
                  \x20       L.Make<int>();\n\
                  \x20       L.Make();\n\
                  \x20       System.Action f = Gzz;\n\
                  \x20   }\n\
                  }\n";
    assert_call_forms(
        "L.cs",
        csharp,
        &[
            ("type argument, free", "Fzz", 7, "L.Run"),
            ("type argument through a value", "Fzz", 8, "L.Run"),
            ("null-conditional", "Gzz", 9, "L.Run"),
            ("null-conditional with a type argument", "Fzz", 10, "L.Run"),
            ("null-conditional chain", "Gzz", 11, "L.Run"),
            ("member after a null-conditional", "Gzz", 12, "L.Run"),
            ("through a value", "Gzz", 13, "L.Run"),
            ("free", "Gzz", 14, "L.Run"),
            ("type argument through the type", "Make", 15, "L.Run"),
            ("through the type", "Make", 16, "L.Run"),
        ],
    );
}

/// Each row is one way Scala writes a call: `(form, target, line,
/// label)`. Type arguments (`fzz[Int]()`) wrap the called name in a
/// `generic_function`, and the call names the function as plainly as one
/// without them does (#444). A method declared without a parameter list
/// is called without one (`subtotal + 1`, `order.subtotal`); a local
/// `val` or a parameter of the same name is read, not called, and so is
/// the declaration's own name (#406).
#[test]
fn scala_calls_in_every_written_form_are_call_sites() {
    let scala = "object M {\n\
                 \x20 def fzz[T](): Int = 1\n\
                 \x20 def run(o: M.type): Int = {\n\
                 \x20   fzz()\n\
                 \x20   fzz[Int]()\n\
                 \x20   o.fzz[Int]()\n\
                 \x20   M.fzz[Int, String]()\n\
                 \x20   o.fzz()\n\
                 \x20 }\n\
                 }\n\
                 class Order(price: Int) {\n\
                 \x20 def subtotal: Int = price\n\
                 \x20 def total: Int = subtotal + 1\n\
                 \x20 def touch(): Unit = {\n\
                 \x20   subtotal\n\
                 \x20 }\n\
                 \x20 def viaThis: Int = this.subtotal\n\
                 \x20 def shadowed: Int = {\n\
                 \x20   val subtotal = 3\n\
                 \x20   subtotal\n\
                 \x20 }\n\
                 \x20 def param(subtotal: Int): Int = subtotal\n\
                 }\n\
                 object Shop {\n\
                 \x20 def run(order: Order): Int = order.subtotal\n\
                 }\n";
    assert_call_forms(
        "M.scala",
        scala,
        &[
            ("free", "fzz", 4, "M.run"),
            ("type argument, free", "fzz", 5, "M.run"),
            ("type argument through a value", "fzz", 6, "M.run"),
            ("type arguments through the object", "fzz", 7, "M.run"),
            ("through a value", "fzz", 8, "M.run"),
            ("bare in an expression", "subtotal", 13, "Order.total"),
            ("bare as a statement", "subtotal", 15, "Order.touch"),
            ("through this", "subtotal", 17, "Order.viaThis"),
            (
                "without parentheses through a value",
                "subtotal",
                25,
                "Shop.run",
            ),
        ],
    );
    // A selection of a name the file declares as a field reads it.
    let fields = "class Line(val qty: Int) { val price = 1 }
                      object Till { def sum(l: Line): Int = l.qty + l.price }
";
    assert_eq!(caller_labels("Line.scala", fields, "qty"), labels(&[]));
    assert_eq!(caller_labels("Line.scala", fields, "price"), labels(&[]));
}

/// Every target's call sites in `source` are exactly its rows' `(line,
/// label)`s: each form is found, and nothing else is.
fn assert_call_forms(file: &str, source: &str, rows: &[(&str, &str, u32, &str)]) {
    let mut want: BTreeMap<&str, Vec<(u32, String)>> = BTreeMap::new();
    for &(_, target, line, label) in rows {
        want.entry(target)
            .or_default()
            .push((line, label.to_string()));
    }
    let got: BTreeMap<&str, Vec<(u32, String)>> = want
        .keys()
        .map(|&target| (target, caller_labels(file, source, target)))
        .collect();
    assert_eq!(got, want, "{file}");
}
