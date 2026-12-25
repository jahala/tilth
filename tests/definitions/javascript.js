// function_declaration
function post() {
work();
}

// generator_function_declaration
function* pages() {
work();
}

// class_declaration
class Ledger {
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

// field_definition
class Purse {
coins = 1;
static size = 1;
}

// lexical_declaration
const LIMIT = 1, FLOOR = 0;

// variable_declaration
var count = 1;

// export_statement
export function send() {}

// export_statement
export default class Till {
}

// export_statement
export default function () {
work();
}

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

// function_expression
work(
function named() {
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
function locals() {
const localConst = 1;
var localVar = 1;
function nested() {}
}

// export_statement
export { post as send_post, pages };

// export_statement
export default class {
}

// lexical_declaration
const { left, right } = pair;

// import_statement
import { sum } from "shop";

// object_pattern
const {
till: { drawer },
floor: ceiling = 1,
...others
} = pair;

// array_pattern
const [head, [deep = 1]] = pair, tail = 1;

// assignment_expression
Shelf.prototype.sort = (rows) => {
work();
};
