function ring() { return 1; }
class Till {
  open() { return 1; }
  static make() { return new Till(); } // calls Till in Till.make (made by its name)
  sell(other) {
    ring(); // calls ring in Till.sell (free)
    this.open(); // calls open in Till.sell (through this)
    other.open(); // calls open in Till.sell (through a value)
    other?.open(); // calls open in Till.sell (through a value that may be missing)
    other.open?.(); // calls open in Till.sell (if it is there)
    Till.make(); // calls make in Till.sell (through the type)
    `${ring()}`; // calls ring in Till.sell (in a template)
    const a = new Till; // calls Till in Till.sell (made without parentheses)
    const b = new books.Till(); // calls Till in Till.sell (made through a module)
    const f = ring; // names ring (a function value)
  }
}
