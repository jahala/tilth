// Type arguments wrap the called name in a `generic_function` (#444). A method
// declared without a parameter list is called without one; a local `val`, a
// field or a parameter of the same name is read (#406).
object M {
  def fzz[T](): Int = 1
  def run(o: M.type): Int = {
    fzz() // calls fzz in M.run (free)
    fzz[Int]() // calls fzz in M.run (type argument, free)
    o.fzz[Int]() // calls fzz in M.run (type argument through a value)
    M.fzz[Int, String]() // calls fzz in M.run (type arguments through the object)
    o.fzz() // calls fzz in M.run (through a value)
  }
}
class Order(price: Int) {
  def subtotal: Int = price
  def total: Int = subtotal + 1 // calls subtotal in Order.total (bare in an expression)
  def touch(): Unit = {
    subtotal // calls subtotal in Order.touch (bare as a statement)
  }
  def viaThis: Int = this.subtotal // calls subtotal in Order.viaThis (through this)
  def shadowed: Int = {
    val subtotal = 3
    subtotal
  }
  def param(subtotal: Int): Int = subtotal
}
class Line(val qty: Int) { val price = 1 }
object Sum {
  def sum(l: Line): Int = l.qty + l.price // names qty (a class parameter); names price (a field)
}
object Make {
  def plain() = new Line(1) // calls Line in Make.plain (made by its name)
  def through() = new books.Line(1) // calls Line in Make.through (made through a package)
  def generic() = new Shelf[Int](1) // calls Shelf in Make.generic (made with a type argument)
  def bare() = new Line // calls Line in Make.bare (made without parentheses)
  def adhoc() = new Line(1) { def more = 2 } // calls Line in Make.adhoc (made with a body)
}
object Shop {
  def run(order: Order): Int = order.subtotal // calls subtotal in Shop.run (without parentheses through a value)
}
