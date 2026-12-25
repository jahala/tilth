// function_definition
int *post(void) {
work();
}

// struct_specifier
struct ledger {
int total;
};

// field_declaration
struct purse {
int coins, notes;
int (*count)(void);
};

// union_specifier
union word {
char byte;
};

// enum_specifier
enum side {
LEFT
};

// type_definition
typedef int money;

// preproc_def
#define LIMIT 1

// preproc_function_def
#define SUM(a, b) a + b

// struct_specifier
struct absent *named(struct absent *a);

// function_definition
int locals(void) {
int local_var = 1;
struct nested { int inner; };
}

// enum_specifier
enum {
RIGHT
};

// declaration
static struct bill {
int total;
} bills[1];
enum { UP } way;

// type_definition
typedef int coin, *coins_of;

// enumerator
enum coin {
PENNY, DIME = 2
};

// declaration
static int opened = 0, *last;
extern int elsewhere;
extern int here = 1;
int shut(void);
static const struct purse purses[] = {
{ .coins = 1 },
};
int (*on_ring)(int) = 0;
DEFINE_LOCK(till);
#ifdef DEBUG
int traced;
#endif
