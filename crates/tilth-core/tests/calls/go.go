// One type argument that could be an expression parses as an index; with one
// argument after it the whole call parses as a conversion to a generic type.
// Either way the call names the function (#444). An index that cannot be a type
// calls an element.
package main

import (
	true "time"

	"example.com/pkg"
)

type nil int
func fzz[T any](xs ...T) {}

func main() {
	fzz(1) // calls fzz in main (free)
	fzz[int]() // calls fzz in main (type argument as an index)
	fzz[int](1) // calls fzz in main (type argument, one argument)
	fzz[int](1, 2) // calls fzz in main (type argument, two arguments)
	fzz[*int]() // calls fzz in main (pointer type argument)
	fzz[**int]() // calls fzz in main (nested pointer type argument)
	fzz[*pkg.T]() // calls fzz in main (qualified pointer type argument)
	fzz[(* /* comment */ ( /* comment */ int))]() // calls fzz in main (parenthesized pointer type argument)
	fzz[*nil]() // calls fzz in main (shadowed predeclared identifier)
	fzz[*true.Time]() // calls fzz in main (shadowed predeclared package name)
	fzz[pkg.T]() // calls fzz in main (qualified type argument)
	pkg.Fzz(1) // calls Fzz in main (through a package)
	pkg.Fzz[int]() // calls Fzz in main (type argument through a package)
	pkg.Fzz[int](1) // calls Fzz in main (type argument through a package, one argument)
	fns := []func(){}
	i := 0
	slots := []*int{}
	fns[i]() // calls fns in main (syntactically ambiguous index)
	fns[*new(int)]() // calls new in main (inside a value index)
	fns[*slots[0]]() // names fns (a value index)
	obj := struct{ handlers []func() }{}
	obj.handlers[* /* comment */ (slots[0])]() // names handlers (a value index through a field)
	fns[0]() // names fns (an element is called)
	f := fzz[int] // names fzz (a function value)
}
