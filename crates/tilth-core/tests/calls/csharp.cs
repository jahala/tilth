// Type arguments wrap the name in a `generic_name`, and a null-conditional call
// reaches its name through a `member_binding_expression`; each still names the
// method (#444). A method group is a value.
class L {
    public L Next;
    public void Fzz<T>() {}
    public void Gzz() {}
    public static void Make<T>() {}
    void Run(L book) {
        Fzz<int>(); // calls Fzz in L.Run (type argument, free)
        book.Fzz<int>(); // calls Fzz in L.Run (type argument through a value)
        book?.Gzz(); // calls Gzz in L.Run (null-conditional)
        book?.Fzz<int>(); // calls Fzz in L.Run (null-conditional with a type argument)
        book?.Next?.Gzz(); // calls Gzz in L.Run (null-conditional chain)
        book?.Next.Gzz(); // calls Gzz in L.Run (member after a null-conditional)
        book.Gzz(); // calls Gzz in L.Run (through a value)
        Gzz(); // calls Gzz in L.Run (free)
        L.Make<int>(); // calls Make in L.Run (type argument through the type)
        L.Make(); // calls Make in L.Run (through the type)
        System.Action f = Gzz; // names Gzz (a method group)
        var a = new L(); // calls L in L.Run (made by its name)
        var b = new Books.L(); // calls L in L.Run (made through a namespace)
        var c = new Shelf<int>(); // calls Shelf in L.Run (made with a type argument)
        var d = new Books.Shelf<int>(); // calls Shelf in L.Run (made with a type argument through a namespace)
        var e = new L { Next = a }; // calls L in L.Run (made with an initializer alone)
    }
}
