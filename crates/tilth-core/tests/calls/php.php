<?php
namespace Books;

function ring() { return 1; }

class Till {
    public function open() { return 1; }
    public static function make() { return new Till(); } // calls Till in Till.make (made by its name)
    public function sell(?Till $other) {
        ring(); // calls ring in Till.sell (free)
        \Books\ring(); // calls ring in Till.sell (by its whole name)
        Shelf\ring(); // calls ring in Till.sell (through a namespace)
        namespace\ring(); // calls ring in Till.sell (through the namespace around it)
        $this->open(); // calls open in Till.sell (through this)
        $other?->open(); // calls open in Till.sell (through a value that may be null)
        Till::make(); // calls make in Till.sell (through the type)
        self::make(); // calls make in Till.sell (through self)
        $a = new \Books\Till(); // calls Till in Till.sell (made by its whole name)
        $b = new Till; // calls Till in Till.sell (made without parentheses)
        $c = new namespace\Till(); // calls Till in Till.sell (made through the namespace around it)
        $f = 'ring'; // names ring (a text)
    }
}
