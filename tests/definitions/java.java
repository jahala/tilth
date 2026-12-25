// class_declaration
class Ledger {
}

// method_declaration
class Bank {
void open() {
work();
}
Bank() {
work();
}
}

// field_declaration
class Purse {
int coins, notes;
}

// record_declaration
record Line(int amount) {
}

// annotation_type_declaration
@interface Audited {
int LEVEL = 1;
}

// interface_declaration
interface Audit {
void check();
}

// constant_declaration
interface Limits {
int LIMIT = 1;
}

// enum_declaration
enum Side {
LEFT;
void turned() {
}
}

// class_declaration
class Outer {
void locals() {
int localVar = 1;
class Nested {}
}
}

// constructor_declaration
class Vault {
Vault() {
work();
}
}

// import_declaration
import java.util.List;

// compact_constructor_declaration
record Coin(int worth) {
Coin {
work();
}
}

// annotation_type_element_declaration
@interface Priced {
int amount() default 1;
}

// constant_declaration
interface Bounds {
int FLOOR = 1, CEILING = 2;
}

// enum_constant
enum Coin {
PENNY, DIME,
@Deprecated NOTE(5) {
int worth() {
return 5;
}
};
}
