# run.sh <out> <shape> <ms> : every rtt, mode and variant, 3 rounds, order reversed every other round
cd /home/user/txb; o=$1; sh=$2; ms=$3; [ -s $o ] || echo "shape,rtt_us,mode,tasks,variant,round,tx_s,p50_us,p99_us" > $o
V=(now rewrite new sql); [ $sh = hold ] && V=(now rewrite new)
for r in 1 2 3; do for ow in 0 250 500; do for m in "1 own" "16 hot"; do set -- $m; [ $sh != status ] && [ $2 = hot ] && [ $sh = invite ] && continue
 L=(${V[@]}); ((r%2)) || L=($(printf '%s\n' "${V[@]}" | tac))
 for v in ${L[@]}; do taskset -c 3 target/release/txb "postgres://postgres@127.0.0.1:$((24571+ow))/postgres" $sh $v $1 $2 $ms "$sh,$((2*ow)),$2,$1,$v,$r" >> $o || echo FAIL $v; done; done; done; done
