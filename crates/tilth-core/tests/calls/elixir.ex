# Every definition is a `call` node, and so is the head it opens with. A head is
# where a function is defined (#377).
defmodule Till do
  def ring(n), do: n # names ring (a definition's head)

  def sell(n) do
    ring(n) # calls ring in Till.sell (free)
    ring n # calls ring in Till.sell (without parentheses)
    n |> ring() # calls ring in Till.sell (in a pipe)
    Till.ring(n) # calls ring in Till.sell (through a module)
    __MODULE__.ring(n) # calls ring in Till.sell (through its own module)
    &ring/1 # names ring (a function value)
  end
end
