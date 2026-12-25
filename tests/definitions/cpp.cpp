// function_definition
int *post() {
work();
}

// function_definition
int Ledger::open() {
work();
}

// class_specifier
class Ledger {
int total;
};

// struct_specifier
struct Purse {
};

// field_declaration
struct Bank {
int coins, notes;
int count();
virtual int close() = 0;
};

// declaration
struct Till {
Till();
template <class T> void ring(T t);
};

// declaration
template <> struct Shelf<int> {
Shelf();
~Shelf();
explicit operator bool() const;
DECLARE_CALL(find, int(int));
};

// union_specifier
union Word {
char byte;
};

// enum_specifier
enum Side {
LEFT
};

// type_definition
typedef int money;

// alias_declaration
using Coin = int;

// namespace_definition
namespace books {
void inside() {
}
}

// preproc_def
#define LIMIT 1

// preproc_function_def
#define SUM(a, b) a + b

// declaration
int prototype(int a);
int global = 1;

// declaration
struct Bill {
struct Deep {
};
} bill;

// linkage_specification
extern "C" {
void linked() {}
}

// linkage_specification
extern "C" void linked_one() {
work();
}

// function_definition
void locals() {
int local_var = 1;
struct Nested { int inner; };
}

// template_declaration
template <class T>
class Crate {
};

// function_definition
struct Vault {
Vault() {
work();
}
~Vault() {}
};

// function_definition
Vault::Vault(int size) {
work();
}

// template_type
template <class T,
class Char>
struct Format<T, Char,
Enabled<T>> {
void print() {
work();
}
};

// enumerator
enum class Coin {
Penny, Dime = 2
};

// declaration
int Till::opened = 0;
extern "C" int elsewhere;
extern "C" {
int linked_one;
}
namespace shop {
const int limit = 3;
std::vector<int> bills{1, 2};
}
