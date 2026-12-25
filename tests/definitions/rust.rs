// function_item
fn post() {
work();
}

// function_signature_item
trait Audit {
fn check(&self);
}

// struct_item
struct Ledger {
total: u8,
}

// union_item
union Word {
byte: u8,
}

// field_declaration
enum Line {
Debit {
amount: u8,
},
}

// type_item
type Money = u8;

// enum_item
enum Side { Left }

// const_item
const LIMIT: u8 = 1;

// static_item
static COUNT: u8 = 1;

// trait_item
trait Report {}

// impl_item
impl Report for Ledger {
fn print() {
fn deep() {}
}
}

// mod_item
mod books {
fn open() {}
}

// macro_definition
macro_rules! entry {
() => {};
}

// function_item
#[proc_macro]
/// Asks.
pub fn query(input: TokenStream) -> TokenStream {
input
}

// function_item
fn locals() {
const LOCAL_CONST: u8 = 1;
static LOCAL_STATIC: u8 = 1;
fn nested() {}
}

// associated_type
trait Shelf {
type Item;
}

// impl_item
impl Ledger {
}

// const_item
const _: () = ();

// use_declaration
use std::fmt;

// scoped_type_identifier
impl shop::Audit for Ledger {
}

// enum_variant
enum Coin {
Penny,
Note(u8),
Bill {
worth: u8,
},
}
