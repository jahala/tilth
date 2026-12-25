// function_declaration
function post() {
work();
}

// generator_function_declaration
function* pages() {
work();
}

// function_signature
function sign(a: string): void;

// class_declaration
class Ledger {
}

// abstract_class_declaration
abstract class Book {
}

// class
const Shelf =
class Rack {
};

// method_definition
class Bank {
open() {
work();
}
}

// abstract_method_signature
abstract class Audit {
abstract check(): void;
}

// public_field_definition
class Purse {
coins = 1;
abstract size: number;
}

// interface_declaration
interface Report {
}

// method_signature
interface Printer {
print(): void;
}

// property_signature
interface Page {
width: number;
}

// type_alias_declaration
type Money = number;

// enum_declaration
enum Side { Left }

// lexical_declaration
const LIMIT = 1, FLOOR = 0;

// variable_declaration
var count = 1;

// internal_module
namespace Books {
function inside() {}
}

// module
module Store {
function within() {}
}

// export_statement
export function send() {}

// export_statement
export const RATE = 1;

// export_statement
export default class Till {
}

// export_statement
export default () => {
work();
};

// export_statement
export { post };

// ambient_declaration
declare function native(): void;

// arrow_function
const settle =
() => {
work();
};

// arrow_function
class Clerk {
stamp =
() => {
work();
};
}

// assignment_expression
shelf.stock =
function () {
work();
};

// assignment_expression
shelf.first = shelf.head =
function first() {
work();
};

// assignment_expression
module.exports =
function () {
work();
};

// assignment_expression
shelf.size = 1;

// function_expression
exports.close =
function () {
work();
};

// function_expression
work(
function () {
work();
});

// generator_function
const table = {
rows:
function* () {
work();
}
};

// lexical_declaration
function locals(shape: {
localSize: number;
}) {
const localConst = 1;
var localVar = 1;
function nested() {}
}

// export_statement
export default class {
}

// export_statement
export namespace Loft {
function above() {}
}

// export_statement
export * from "shop";

// lexical_declaration
const { left, right } = pair;

// import_statement
import { sum } from "shop";

// object_pattern
export const { drawer, floor: ceiling } = pair;

// statement_block
declare global {
interface Window {
till: number;
}
function ring(): void;
}

// module
declare module "shop" {
export function sell(): void;
}

// enum_assignment
enum Coin {
Penny = 1,
// property_identifier
Dime,
}
