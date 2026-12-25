// A call of a macro is written as one of a function.
#define TWICE(n) ((n) * 2)
int ring(int n) { return n; }
struct till { int (*open)(int); };
int sell(struct till t, struct till *p) {
  int n = ring(1); // calls ring in sell (free)
  n += TWICE(n); // calls TWICE in sell (a macro)
  n += t.open(1); // calls open in sell (a field that points to a function)
  n += p->open(1); // calls open in sell (such a field through a pointer)
  int (*f)(int) = ring; // names ring (a function value)
  return n;
}
