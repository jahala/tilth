# defmodule
defmodule Shop.Ledger do
end

# def
defmodule Bank do
def open(a) when a > 1 do
work()
end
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
