// A call through a type or a namespace, at any depth, and a call to a template
// name the function as plainly as a free call does (#439).
struct Ledger {
  static Ledger forge();
  int settle() const;
  int twice() const;
};
int tally(int n);
int Ledger::twice() const {
  int a = this->settle(); // calls settle in Ledger.twice (through this)
  return a + settle(); // calls settle in Ledger.twice (bare name in a method)
}
int main() {
  Ledger book = Ledger::forge(); // calls forge in main (through the type)
  Ledger *p = &book;
  int n = tally(1); // calls tally in main (free)
  n += book.settle(); // calls settle in main (through a value)
  n += p->settle(); // calls settle in main (through a pointer)
  n += ::tally(2); // calls tally in main (global scope)
  n += acct::books::tally(3); // calls tally in main (nested namespace)
  n += tally<int>(4); // calls tally in main (template)
  n += book.template settle<int>(); // calls settle in main (dependent template method)
  Ledger copy = Ledger::template forge<int>(); // calls forge in main (dependent template through the type)
  return n + Ledger().settle(); // calls Ledger in main (constructor); settle in main (through a returned value)
}
