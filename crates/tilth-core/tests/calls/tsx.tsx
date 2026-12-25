function ring() { return 1; }
class Till {
  open() { return 1; }
  #count() { return 1; }
  static make() { return new Till(); } // calls Till in Till.make (made by its name)
  sell(other: any) {
    ring(); // calls ring in Till.sell (free)
    this.open(); // calls open in Till.sell (through this)
    other.open(); // calls open in Till.sell (through a value)
    other?.open(); // calls open in Till.sell (through a value that may be missing)
    other.open?.(); // calls open in Till.sell (if it is there)
    this.#count(); // calls #count in Till.sell (a private method, through this)
    other.#count(); // calls #count in Till.sell (a private method, through a value)
    Till.make(); // calls make in Till.sell (through the type)
    `${ring()}`; // calls ring in Till.sell (in a template)
    const a = new Till; // calls Till in Till.sell (made without parentheses)
    const b = new books.Till(); // calls Till in Till.sell (made through a module)
    ring<number>(); // calls ring in Till.sell (with a type argument)
    const c = new Till<number>(); // calls Till in Till.sell (made with a type argument)
    const f = ring; // names ring (a function value)
  }
}
function Row() { return null; }
function Table() {
  const row = <Row/>; // calls Row in Table (an element alone)
  const rows = <Row>text</Row>; // calls Row in Table (an element around others)
  const other = <books.Row size="2"/>; // calls Row in Table (an element through a module)
  const host = <table/>; // names table (an element of the page)
  return rows;
}
