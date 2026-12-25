// The grammar gives a call a lower precedence than a binary operator, so
// `tally(2) + book.settle()` parses as `(tally(2) + book.settle)()`: the name
// before the `(` is still what is called, however deep it sits (#439).
struct Ledger {
    static func forge() -> Ledger { return Ledger() } // calls Ledger in Ledger.forge (constructor)
    func settle() -> Int { return 0 }
    func twice() -> Int {
        let a = self.settle() // calls settle in Ledger.twice (through self)
        return a + settle() // calls settle in Ledger.twice (bare name after an operator)
    }
}
func tally(_ n: Int) -> Int { return n + 1 }
func run() -> Int {
    let book = Ledger.forge() // calls forge in run (through the type)
    var n = tally(1) // calls tally in run (free)
    n += book.settle() // calls settle in run (through a value)
    n = tally(2) + book.settle() // calls tally in run (free before an operator); settle in run (through a value after an operator)
    n = n + 2 * book.settle() // calls settle in run (through a value two operators deep)
    let other: Ledger = .forge() // calls forge in run (implicit member)
    return n
}
