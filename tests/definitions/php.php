<?php

// function_definition
function post() {
work();
}

// class_declaration
class Ledger {
}

// method_declaration
class Bank {
function open() {
work();
}
}

// property_declaration
class Purse {
private $coins, $notes;
}

// const_declaration
class Limits {
const LEFT = 1, RIGHT = 2;
}

// const_declaration
const LIMIT = 1;

// interface_declaration
interface Audit {
function check();
}

// trait_declaration
trait Report {
}

// enum_declaration
enum Side {
case Left;
function turned() {
}
}

// namespace_definition
namespace Books {
function inside() {}
}

// const_declaration
function locals() {
const LOCAL_CONST = 1;
function nested() {}
}

// use_declaration
class Counter {
use Report;
}

// namespace_use_declaration
use Books\Shelf;

// namespace_definition
namespace Books\Till {
class Drawer {
function open() {}
}
}

// enum_case
enum Coin: int {
case Penny = 1;
case Dime = 2;
}
