// function_definition
def post() = {
work()
}

// class_definition
class Ledger {
}

// object_definition
object Books {
def open() =
1
}

// trait_definition
trait Report {
}

// function_declaration
trait Audit {
def check(
): Unit
}

// type_definition
type Money = Int

// enum_definition
enum Side {
case Left
def turned() =
1
}

// simple_enum_case
enum Coin {
case Penny, Dime
// full_enum_case
case Note(size: Int)
}

// val_declaration
trait Page {
val width: Int
val left, right: Int
}

// var_declaration
trait Sheet {
var height: Int
}

// val_definition
val first, Second = 1
val Some(inner) = pair
val whole @ (part: Int, None) = pair

// import_declaration
import shop.Till

// using_directive
//> using dep "shop"

// val_definition
val rate = 1

// val_definition
val (top, bottom) = pair

// var_definition
var total = 1

// val_definition
val limit =
1

// val_definition
val (left, right) = pair

// var_definition
var count =
1

// val_definition
def locals() = {
val localVal =
1
var localVar =
1
def nested() =
1
}
