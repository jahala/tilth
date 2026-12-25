class Till:
    def ring(self):
        return 1

    def sell(self, other):
        self.ring()  # calls ring in Till.sell (through self)
        other.ring()  # calls ring in Till.sell (through a value)
        Till().ring()  # calls Till in Till.sell (made by its name); ring in Till.sell (through a made value)
        books.Till()  # calls Till in Till.sell (made through a module)
        f = other.ring  # names ring (a function value)


def pay():
    return 1


def close():
    pay()  # calls pay in close (free)
    [pay() for _ in range(2)]  # calls pay in close (in a comprehension)
    f"{pay()}"  # calls pay in close (in a string)
