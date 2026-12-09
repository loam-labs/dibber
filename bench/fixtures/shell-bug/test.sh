. ./lib.sh
out=$(printf 'a\nb\nc\n' | last 2 | tr '\n' ' ')
[ "$out" = "b c " ] || { echo "got: $out"; exit 1; }
echo ok
