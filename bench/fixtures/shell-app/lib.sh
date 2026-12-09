# Small text helpers for shell scripts.

# shout TEXT: print TEXT in capitals.
shout() { printf '%s\n' "$1" | tr '[:lower:]' '[:upper:]'; }

# count_words TEXT: print how many words TEXT has.
count_words() { set -- $1; echo $#; }
