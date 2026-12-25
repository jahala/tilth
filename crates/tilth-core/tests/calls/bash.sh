# Every command that runs by a name calls it.
ring() {
  :
}
sell() {
  ring # calls ring in sell (alone)
  ring 1 2 # calls ring in sell (with arguments)
  ring | sort # calls ring in sell (in a pipe)
  local n="$(ring)" # calls ring in sell (substituted)
  if ring; then :; fi # calls ring in sell (as a condition)
  COINS=1 ring # calls ring in sell (after a variable)
  echo ring # names ring (an argument)
}
