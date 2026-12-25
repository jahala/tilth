# A method is called without parentheses, which the grammar reads as a bare
# `identifier`, the same node as a local variable. A name is a local after
# something in its scope binds it, and a method call everywhere else (#376).
class Order
  def subtotal
    10
  end

  def total
    subtotal + tax # calls subtotal in Order.total (bare); tax in Order.total (bare)
  end

  def tax
    compute_tax subtotal # calls compute_tax in Order.tax (an argument, no parentheses); subtotal in Order.tax (bare, as an argument)
  end

  def compute_tax(subtotal)
    subtotal * 0.2 # names subtotal (a parameter)
  end

  def late
    subtotal # calls subtotal in Order.late (bare, before it is a local)
    subtotal = 1
    subtotal # names subtotal (a local)
  end

  def each_tax(lines)
    lines.map { |subtotal| subtotal } # names subtotal (a block's parameter)
    lines.each { tax } # calls tax in Order.each_tax (bare, in a block)
  end

  def matched(order)
    case order
    in {subtotal:} then subtotal # names subtotal (bound by a pattern)
    end
  end

  def through(other)
    self.tax # calls tax in Order.through (through self)
    other.tax() # calls tax in Order.through (through a value)
    other&.tax # calls tax in Order.through (safe navigation)
    Order.open(1) # calls open in Order.through (through the type)
  end
end
