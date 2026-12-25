# defmodule
defmodule Shop.Ledger do
end

# def
defmodule Bank do
def open(a) when a > 1 do
work()
end
end

# def
defmodule Heads do
def sum(a, b \\ 1)
def sum(a, b), do: a + b
defp less(a) when a > 1
defmacro more(a)
defmacrop most
end

# defp
defmodule Bank1 do
defp close, do: 1
end

# defmacro
defmodule Bank2 do
defmacro post(a) do
quote do
def injected, do: 1
end
end
end

# defmacrop
defmodule Bank3 do
defmacrop sign(a), do: a
end

# defguard
defmodule Bank4 do
defguard is_left(a) when a > 1
end

# defguardp
defmodule Bank5 do
defguardp is_right(a) when a > 1
end

# defdelegate
defmodule Bank6 do
defdelegate count(a), to: Shop
end

# defstruct
defmodule Purse do
defstruct [:coins]
end

# defexception
defmodule Broke do
defexception [:message]
end

# defprotocol
defprotocol Audit do
def check(a)
end

# defimpl
defimpl Audit, for: Purse do
def check(a), do: a
end

# defprotocol
defmodule Outer do
defprotocol Inner do
[[def deep_in_protocol, do: 1]]
end
end

# defimpl
defmodule Outer1 do
defimpl Audit do
[[def deep_in_impl, do: 1]]
end
end

# def
def top do
[def deep_in_def, do: 1]
end

# def
defmodule Outer2 do
def holds do
[[def too_deep, do: 1]]
end
end

# @type
defmodule Types do
@type side :: :left | :right
end

# @typep
defmodule Types1 do
@typep shape(a) :: {:ok, a}
end

# @opaque
defmodule Types2 do
@opaque token :: binary
end

# @callback
defmodule Behaves do
@callback fetch(key :: term) :: {:ok, term}
end

# @macrocallback
defmodule Behaves1 do
@macrocallback expand(ast :: term) :: term
end

# defmodule
defmodule Outer3 do
defmodule Inner1 do
def in_inner, do: 1
end
end

# alias
alias Shop.Ledger

# import
import Shop.Ledger

# use
defmodule Uses do
use Shop.Ledger
end

# require
require Shop.Ledger

# defmodule
defmodule Outer4 do
defmodule Inner2 do
defmodule Innermost do
def in_innermost, do: 1
end
end
defprotocol Audit1 do
def check1(a)
end
end
