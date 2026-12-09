# Tests for lib.sh. Run: sh test.sh
. ./lib.sh

test_shout() {
  [ "$(shout hi)" = "HI" ] || { echo "shout failed"; return 1; }
}

test_count_words() {
  [ "$(count_words "one two three")" = 3 ] || { echo "count_words failed"; return 1; }
}

test_shout && test_count_words && echo ok
