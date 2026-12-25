class Till {
    static Till open() { return new Till(); } // calls Till in Till.open (made by its name)
    int ring() { return 1; }
    int sell(Till other) {
        int n = ring(); // calls ring in Till.sell (free)
        n += this.ring(); // calls ring in Till.sell (through this)
        n += other.ring(); // calls ring in Till.sell (through a value)
        n += Till.open().ring(); // calls open in Till.sell (through the type); ring in Till.sell (through a returned value)
        n += this.<Integer>ring(); // calls ring in Till.sell (with a type argument)
        java.util.function.Supplier<Till> f = Till::open; // names open (a method reference)
        Object a = new books.Till(); // calls Till in Till.sell (made through a package)
        Object b = new Shelf<String>(); // calls Shelf in Till.sell (made with a type argument)
        Object c = new Shelf<>(); // calls Shelf in Till.sell (made with an inferred type argument)
        Object d = new books.Shelf<String>(); // calls Shelf in Till.sell (made with a type argument through a package)
        Object e = new Till() { }; // calls Till in Till.sell (made with a body)
        Object g = other.new Drawer(); // calls Drawer in Till.sell (made inside a value)
        Object h = new Till[2]; // names Till (an array of them)
        return n;
    }
}
