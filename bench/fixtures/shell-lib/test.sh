. ./lib.sh
[ "$(greet bob)" = "hello, bob" ] || { echo "greet failed"; exit 1; }
echo ok
