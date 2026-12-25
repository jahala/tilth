// file_scoped_namespace_declaration
namespace Shop;

// class_declaration
class Ledger {
}

// method_declaration
class Bank {
void Open() {
Work();
}
Bank() {
Work();
}
}

// struct_declaration
struct Purse {
}

// record_declaration
record Line(int Amount);
record struct Coin(int Worth);

// interface_declaration
interface Audit {
void Check();
}

// enum_declaration
enum Side {
Left
}

// variable_declaration
class Limits {
int coins, notes;
}

// variable_declaration
class Rates {
const
int LEFT = 1, RIGHT = 2;
event Sent Changed;
}

// variable_declaration
var top = 1;

// property_declaration
class Page {
int Width { get; set; }
}

// namespace_declaration
namespace Books {
class Inside {
}
}

// variable_declaration
class Outer {
void Locals() {
int localVar = 1;
}
}

// constructor_declaration
class Vault {
Vault() {
Work();
}
}

// using_directive
using System;

// delegate_declaration
delegate void Sent(int amount);

// destructor_declaration
class Till {
~Till() {
Work();
}
}

// operator_declaration
class Money {
public static Money operator +(Money a, Money b) {
return a;
}
}

// conversion_operator_declaration
class Coins {
public static implicit operator int(Coins coins) => 1;
}

// indexer_declaration
class Shelf {
public int this[int at] {
get { return 1; }
}
}

// tuple_pattern
var (left, (right, _)) = pair;

// namespace_declaration
namespace Books.Till {
class Drawer {
void Open() {}
}
}

// enum_member_declaration
enum Coin {
Penny, Dime = 2
}
