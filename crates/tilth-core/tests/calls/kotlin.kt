class Till {
    fun ring(): Int = 1
    fun sell(other: Till?): Int {
        ring() // calls ring in Till.sell (free)
        this.ring() // calls ring in Till.sell (through this)
        other!!.ring() // calls ring in Till.sell (through a value)
        other?.ring() // calls ring in Till.sell (through a value that may be null)
        Till().ring() // calls Till in Till.sell (made by its name); ring in Till.sell (through a made value)
        books.Till() // calls Till in Till.sell (made through a package)
        repeat(2) { ring() } // calls repeat in Till.sell (with a block after its arguments); ring in Till.sell (in a block)
        run { 1 } // calls run in Till.sell (with a block alone)
        val f = ::ring // names ring (a function value)
        return 1
    }
}
