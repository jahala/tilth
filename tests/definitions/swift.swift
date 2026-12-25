// function_declaration
func post() {
work()
}

// class_declaration
class Ledger {
func open() {
work()
}
init() {
work()
}
}

// class_declaration
struct Purse {
}

// class_declaration
enum Side {
case left
func turned() {
}
}

// class_declaration
actor Clerk {
func stamp() {
}
}

// class_declaration
extension Purse {
func empty() {
}
}

// protocol_declaration
protocol Report {
}

// protocol_function_declaration
protocol Audit {
func check(
)
}

// protocol_property_declaration
protocol Page {
var width: Int { get }
}

// property_declaration
let limit =
1

// property_declaration
class Bank {
var coins = 1
}

// property_declaration
func locals() {
let localLet =
1
func nested() {
}
}

// init_declaration
class Vault {
init() {
work()
}
}

// init_declaration
protocol Safe {
init(size: Int)
}

// deinit_declaration
class Till {
deinit {
work()
}
}

// typealias_declaration
typealias Money = Int

// property_declaration
let (left, right) = pair

// import_declaration
import Shop

// associatedtype_declaration
protocol Shelf {
associatedtype Item: Equatable
}

// subscript_declaration
struct Drawer {
subscript(at: Int) -> Int {
work()
}
}

// subscript_declaration
protocol Indexed {
subscript(at: Int) -> Int { get }
}

// enum_entry
enum Payment {
case cash, card(number: Int)
case none = 1
}

// property_declaration
let width = 1, height = 2
let (inner, (deep, _)) = pair
