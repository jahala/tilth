// A turbofish wraps the called path in a `generic_function` (#444). One that is
// not called is a function value.
pub fn fzz<T>() {}
pub struct L;
impl L {
    pub fn gzz<T>(&self) {}
    pub fn make<T>() -> L { L }
    fn twice(&self) {
        self.gzz::<u8>(); // calls gzz in L.twice (turbofish through self)
        Self::make::<u8>(); // calls make in L.twice (turbofish through Self)
    }
}
fn main() {
    fzz::<()>(); // calls fzz in main (free, unit type argument)
    fzz::<u8>(); // calls fzz in main (free turbofish)
    let b = L::make::<u8>(); // calls make in main (turbofish through the type)
    b.gzz::<u8>(); // calls gzz in main (turbofish through a value)
    crate::fzz::<u8>(); // calls fzz in main (turbofish through a path)
    b.gzz(); // calls gzz in main (through a value)
    L::make(); // calls make in main (through the type)
    let f = fzz::<u8>; // names fzz (a function value)
}
macro_rules! tray { () => { 1 }; }
fn marked(b: L) {
    tray!(); // calls tray in marked (a macro)
    crate::tray!(); // calls tray in marked (a macro through a path)
    println!("{}", tray!()); // calls println in marked (a macro); tray in marked (a macro among another's arguments)
    println!("{}", tray![]); // calls println in marked (a macro); tray in marked (the same with brackets)
    println!("{}", tray != (1)); // calls println in marked (a macro)
}
