# last N: print the last N lines of stdin.
last() { tail -n "$(($1 + 1))"; }
