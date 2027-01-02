// import
import shop.Till

// function_declaration
fun post() {
work()
}

// class_declaration
class Ledger {
fun open() {
work()
}
}

// class_declaration
interface Audit {
fun check()
}

// class_declaration
fun interface Check {
}

// class_declaration
enum class Side {
LEFT;
fun turned() {
}
}

// class_declaration
annotation class Audited

// class_declaration
data class Line(val amount: Int)

// type_alias
typealias Cents = Int
public typealias Rates<T> = Map<T, Cents>

// object_declaration
object Books {
}

// companion_object
class Bank {
companion object Vault {
fun close() {}
}
}

// property_declaration
val limit = 1

// property_declaration
class Purse {
var coins = 1
}

// property_declaration
fun locals() {
val localVal = 1
fun nested() {}
}

// property_declaration
val (left, right) = pair

// variable_declaration
val ceiling = 1

// secondary_constructor
class Drawer(val size: Int) {
constructor() : this(1) {
work()
}
}

// companion_object
class Shelf {
companion object {
val width = 1
fun make() {}
}
}

// multi_variable_declaration
val (first, _, third) = pair

// enum_entry
enum class Coin {
PENNY, DIME,
NOTE {
fun worth() = 5
}
}
