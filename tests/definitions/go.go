// function_declaration
func post() {
work()
}

// method_declaration
func (l *Ledger) open() {
work()
}

// function_declaration
func add(a int) int

// method_declaration
func (l *Ledger) sub(a int)

// type_spec
type Ledger struct {
total int
}

// field_declaration
type Purse struct {
coins, notes int
Ledger
}

// method_elem
type Audit interface {
check()
}

// type_alias
type Money = int

// const_spec
const LIMIT = 1

// const_spec
const (
Left = 1
Right = 2
)

// var_spec
var count, floor int

// var_spec
func locals() {
const localConst = 1
var localVar = 1
type localType int
}

// type_spec
type Side int

// type_spec
type (
Till struct{}
Printer interface {
print()
}
_ struct{}
)

// var_spec
var (
ceiling = 1
_ Audit = nil
_, lone = 1, 2
)

// import_declaration
import "fmt"

// var_spec
var _, opened = work()
