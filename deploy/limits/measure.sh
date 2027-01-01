#!/usr/bin/env bash
# measure.sh ADDR PART: one part of the limits test, called by run.sh, which puts the files that it needs beside it.
# Prints for each step what came back, and how much of the two cores the server, the database and the tester took.
set -euo pipefail
cd "$(dirname "$0")"; A=$1; export PHOTO=$PWD/photo.jpg BADGES=$(cat word); ulimit -n 20000
cpu() { # seconds of processor time so far of the server and of the database with all its helpers (db.pid is its first process)
  { cat /proc/$(cat server.pid)/stat /proc/[0-9]*/stat 2>/dev/null || true; } | sed 's/(.*)/x/' | awk -v p="$(cat db.pid)" -v me="$(cat server.pid)" 'NR==1{s=($14+$15)/100;next} ($4==p||$1==p)&&$1!=me{d+=($14+$15)/100} END{print s,d+0}' || true; }
run() { # NAME SECONDS SPEC...
  local name=$1 sec=$2; shift 2; local b e t; b=$(cpu); t0=$(date +%s.%N)
  echo "## $name: $*"; { TIMEFORMAT='tester-cpu %U %S'; time ./load "$A" tokens "$sec" "$@"; } 2>&1
  e=$(cpu); awk -v b="$b" -v e="$e" -v s="$(awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN{print b-a}')" 'BEGIN{split(b,x," ");split(e,y," ");printf "cores: server %.2f database %.2f over %.0f s\n",(y[1]-x[1])/s,(y[2]-x[2])/s,s}'
  awk '/MemAvailable/{printf "memory free %d MB, ",$2/1024}' /proc/meminfo; awk '/VmRSS/{r=$2}/VmHWM/{h=$2}END{printf "server %d MB now, %d MB at most\n",r/1024,h/1024}' /proc/$(cat server.pid)/status; }
case $2 in
warm) ./load "$A" tokens 15 sale:8 scan:4 name:2 list:2 busy:8 copy:4;;
both) bash "$0" "$A" people; bash "$0" "$A" sales;;
one) for k in sale scan name cust today list photo look; do run "one till $k" 4 $k:1; done;;
kinds) for k in sale:16 busy:16 hot:16 huge:4 scan:16 name:8 stock:4 cust:4 list:8 today:8 profit:4 debts:4 copy:16 photo:8 come:16 spend:16 order:16 buy:8 send:8; do run "flat out $k" 6 $k; done;;
# people: each does one thing every 3 seconds, one sale in seven of them, a third of the people with the phone app
people) for n in ${N:-60 150 300 600 900 1200 1800 2400}; do run "people $n" 20 shop:$((n*2/3)):$((n*2/9)) fam:$((n/3)):$((n/9)); done;;
sales) for r in ${R:-10 25 50 75 100 150 200 250 300 400}; do run "sales $r a second with scans" 15 busy:200:$r scan:100:$((r*3)) name:50:$((r/2+1)); sleep 2; done;;
over) run "before" 10 shop:60:20; run "far too many" 20 shop:2000:2000 fam:900:900; run "right after" 10 shop:60:20;;
long) run "long rush" "${L:-300}" busy:100:${R:-60} scan:60:180 fam:100:40;;
esac
