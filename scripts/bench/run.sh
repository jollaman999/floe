#!/usr/bin/env bash
# End-to-end cursor latency benchmark: Floe, Deskflow and Lan Mouse, each as
# one server and one client in throwaway Docker containers on a bridge
# network. See README.md for the method.
#
#   scripts/bench/run.sh [--tools "floe deskflow lanmouse"]
#                        [--conds "clean lossy busy"] [--rates "1000 125"]
#                        [--runs 5] [--out DIR] [--no-build] [--keep]
#                        [--quiet-load 3] [--quiet-max-min 30]
#                        [--srv-cpus 2,3] [--cli-cpus 4,5]
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
IMAGE=floe-bench:latest
NET=floe-bench
LABEL=floe-bench=1
SRV_CPUS=2,3
CLI_CPUS=4,5
TOOLS="floe deskflow lanmouse"
CONDS="clean lossy busy"
RATES="1000 125"
RUNS=5
OUT="$REPO/target/bench/$(date +%Y%m%d-%H%M%S)"
BUILD=1
KEEP=0
# Before each run, wait (up to QUIET_MAX_MIN minutes) until the host's
# 1-minute load average is below QUIET_LOAD; 0 does not wait. A run after
# which the load is twice that is done again (up to 3 times).
QUIET_LOAD=3
QUIET_MAX_MIN=30
# The stroke start on the client screen; strokes run 800 px right, then back.
START_X=560

while [ $# -gt 0 ]; do
	case "$1" in
	--tools) TOOLS=$2; shift 2 ;;
	--conds) CONDS=$2; shift 2 ;;
	--rates) RATES=$2; shift 2 ;;
	--runs) RUNS=$2; shift 2 ;;
	--out) OUT=$2; shift 2 ;;
	--no-build) BUILD=0; shift ;;
	--keep) KEEP=1; shift ;;
	--quiet-load) QUIET_LOAD=$2; shift 2 ;;
	--quiet-max-min) QUIET_MAX_MIN=$2; shift 2 ;;
	--srv-cpus) SRV_CPUS=$2; shift 2 ;;
	--cli-cpus) CLI_CPUS=$2; shift 2 ;;
	*) echo "unknown option $1" >&2; exit 2 ;;
	esac
done

log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

cleanup() {
	[ "$KEEP" = 1 ] && return
	local ids
	ids=$(docker ps -aq --filter "label=$LABEL")
	[ -n "$ids" ] && docker rm -f $ids >/dev/null
	docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT

if [ "$BUILD" = 1 ]; then
	log "building $IMAGE"
	docker build -q -t "$IMAGE" "$HERE" >/dev/null
fi
docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null
mkdir -p "$OUT"

# start NAME CPUS ENV... : a container that idles until commands come in.
start() {
	local name=$1 cpus=$2
	shift 2
	local envs=()
	for e in "$@"; do envs+=(-e "$e"); done
	docker run -d --name "$name" --hostname "$name" --label "$LABEL" --network "$NET" \
		--cap-add NET_ADMIN --cap-add SYS_NICE --cpuset-cpus "$cpus" \
		"${envs[@]}" "$IMAGE" sleep infinity >/dev/null
}

x11() { # an X display of 1920x1080 without pointer acceleration
	docker exec -d "$1" Xvfb :0 -screen 0 1920x1080x24 -nolisten tcp
	for _ in $(seq 50); do docker exec "$1" xset q >/dev/null 2>&1 && break; sleep 0.1; done
	docker exec "$1" xset m 1/1 1
}

sway_headless() {
	docker exec "$1" bash -c 'mkdir -p "$XDG_RUNTIME_DIR" ~/.config/sway && chmod 700 "$XDG_RUNTIME_DIR" &&
		printf "output HEADLESS-1 resolution 1920x1080 position 0 0\ninput type:pointer accel_profile flat\n" > ~/.config/sway/config'
	docker exec -d "$1" bash -c 'sway > /tmp/sway.log 2>&1'
	for _ in $(seq 50); do docker exec "$1" test -S "/tmp/xdg/$WAYLAND" 2>/dev/null && break; sleep 0.1; done
	# The seat has a pointer only while a virtual pointer exists.
	docker exec -d "$1" inject-wl hold
}
WAYLAND=wayland-1

wait_log() { # CONTAINER FILE PATTERN
	for _ in $(seq 100); do
		docker exec "$1" grep -q "$3" "$2" 2>/dev/null && return 0
		sleep 0.1
	done
	log "timed out waiting for '$3' in $1:$2"
	docker exec "$1" tail -20 "$2" >&2 || true
	return 1
}

ip_of() { docker inspect -f "{{(index .NetworkSettings.Networks \"$NET\").IPAddress}}" "$1"; }

setup_floe() {
	local s=fbench-floe-srv c=fbench-floe-cli
	start $s $SRV_CPUS DISPLAY=:0
	start $c $CLI_CPUS DISPLAY=:0
	x11 $s
	x11 $c
	docker exec $s floe pair --save |
		docker exec -i $c bash -c 'mkdir -p ~/.config/floe && umask 077 && sed "s/^/secret = /" > ~/.config/floe/floe.conf'
	docker exec -d $s bash -c 'floe server --side right > /tmp/tool.log 2>&1'
	docker exec -d $c bash -c "floe client --server $s --name cli > /tmp/tool.log 2>&1"
	wait_log $s /tmp/tool.log "input capture started"
	docker exec $s floe --version >"$OUT/version-floe.txt"
}

setup_deskflow() {
	local s=fbench-deskflow-srv c=fbench-deskflow-cli node
	start $s $SRV_CPUS DISPLAY=:0
	start $c $CLI_CPUS DISPLAY=:0
	x11 $s
	x11 $c
	# TLS with peer fingerprint checks is Deskflow's default: each side gets
	# a certificate and trusts the other's, as accepting both in the GUI does.
	for node in $s $c; do
		docker exec $node bash -c 'd=~/.config/Deskflow/tls; mkdir -p $d && cd $d &&
			openssl req -x509 -nodes -newkey rsa:2048 -days 30 -subj /CN=Deskflow \
				-keyout k.pem -out c.pem 2>/dev/null && cat k.pem c.pem > deskflow.pem &&
			echo "v2:sha256:$(openssl x509 -in c.pem -outform DER | sha256sum | cut -d" " -f1)" > /tmp/fp &&
			rm k.pem c.pem'
	done
	docker exec $s cat /tmp/fp | docker exec -i $c bash -c 'cat > ~/.config/Deskflow/tls/trusted-servers'
	docker exec $c cat /tmp/fp | docker exec -i $s bash -c 'cat > ~/.config/Deskflow/tls/trusted-clients'
	printf '[core]\ncomputerName=%s\n[server]\nexternalConfig=true\nexternalConfigFile=/root/deskflow-server.conf\n[computer_%s]\nname=%s\n[computer_%s]\nname=%s\n' \
		$s $s $s $c $c | docker exec -i $s bash -c 'cat > ~/.config/Deskflow/Deskflow.conf'
	printf 'section: links\n\t%s:\n\t\tright = %s\n\t%s:\n\t\tleft = %s\nend\n' $s $c $c $s |
		docker exec -i $s bash -c 'cat > /root/deskflow-server.conf'
	printf '[core]\ncomputerName=%s\n[client]\nremoteHost=%s\n' $c $s |
		docker exec -i $c bash -c 'cat > ~/.config/Deskflow/Deskflow.conf'
	docker exec -d $s bash -c 'deskflow-core server > /tmp/tool.log 2>&1'
	sleep 1
	docker exec -d $c bash -c 'deskflow-core client > /tmp/tool.log 2>&1'
	wait_log $s /tmp/tool.log "accepted client connection"
	sleep 1
	docker exec $s dpkg-query -W deskflow >"$OUT/version-deskflow.txt"
}

setup_lanmouse() {
	local s=fbench-lanmouse-srv c=fbench-lanmouse-cli fp
	start $s $SRV_CPUS XDG_RUNTIME_DIR=/tmp/xdg WAYLAND_DISPLAY=$WAYLAND \
		WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
	start $c $CLI_CPUS DISPLAY=:0 XDG_RUNTIME_DIR=/tmp/xdg
	sway_headless $s
	x11 $c
	docker exec $c bash -c 'mkdir -p /tmp/xdg && chmod 700 /tmp/xdg'
	# The sending side: the client is to the right. Its own emulation (for
	# input coming back) is the dummy backend: the wlroots one waits for a
	# seat keyboard, which a headless Sway without devices never has.
	docker exec $s bash -c "mkdir -p ~/.config/lan-mouse && printf '[[clients]]\nposition = \"right\"\nhostname = \"$c\"\nips = [\"$(ip_of $c)\"]\nactivate_on_startup = true\n' > ~/.config/lan-mouse/config.toml"
	docker exec -d $s bash -c 'lan-mouse --capture-backend layer-shell --emulation-backend dummy daemon > /tmp/tool.log 2>&1'
	wait_log $s /tmp/tool.log "using outputs: \[\"HEADLESS-1\"\]"
	# The receiving side authorizes the sender's certificate, as the GUI's
	# Authorize button does.
	fp=$(docker exec $s bash -c 'openssl x509 -in ~/.config/lan-mouse/lan-mouse.pem -outform DER | sha256sum | cut -d" " -f1 | sed "s/../&:/g; s/:$//"')
	docker exec $c bash -c "mkdir -p ~/.config/lan-mouse && printf '[authorized_fingerprints]\n\"$fp\" = \"$s\"\n' > ~/.config/lan-mouse/config.toml"
	docker exec -d $c bash -c 'lan-mouse --emulation-backend x11 daemon > /tmp/tool.log 2>&1'
	wait_log $c /tmp/tool.log "using emulation backend: X11"
	docker exec $s lan-mouse --version | head -1 >"$OUT/version-lanmouse.txt"
}

injector() { # TOOL -> the injector command on its server
	if [ "$1" = lanmouse ]; then echo inject-wl; else echo inject-x11; fi
}

client_x() { docker exec "$1" xdotool getmouselocation | sed -E 's/^x:([0-9-]+).*/\1/'; }

# ensure_remote TOOL: the client takes the pointer; crosses over if not.
ensure_remote() {
	local t=$1 s=fbench-$1-srv c=fbench-$1-cli inj x0 x1 nudge
	inj=$(injector "$t")
	for attempt in 1 2 3 4 5; do
		x0=$(client_x $c)
		# A nudge toward the middle, so a cursor resting on an edge moves too.
		if [ "$x0" -gt 960 ]; then nudge=-20; else nudge=20; fi
		docker exec $s chrt -f 50 $inj run --out /tmp/probe.txt --strokes 0 --lead-px $nudge >/dev/null
		x1=$(client_x $c)
		[ "$x1" != "$x0" ] && return 0
		log "$t: client cursor did not move ($x0), crossing over (attempt $attempt)"
		docker exec $s $inj cross
		sleep 2
	done
	log "$t: could not take the client's pointer"
	return 1
}

condition() { # TOOL COND on|off
	local s=fbench-$1-srv c=fbench-$1-cli node
	case "$2:$3" in
	lossy:on)
		# Both directions: 1% loss and 2 ms of jitter (uniform 0 to 4 ms,
		# netem cannot go below zero, so the mean delay is 2 ms).
		for node in $s $c; do docker exec $node tc qdisc replace dev eth0 root netem delay 2ms 2ms loss 1%; done ;;
	lossy:off)
		for node in $s $c; do docker exec $node tc qdisc del dev eth0 root 2>/dev/null || true; done ;;
	busy:on)
		# Twice as many CPU hogs as the client has CPUs.
		docker exec -d $c stress-ng --cpu "$(hogs)" --cpu-method matrixprod --quiet
		sleep 1 ;;
	busy:off)
		docker exec $c pkill -x stress-ng || true
		sleep 0.5 ;;
	esac
}

hogs() { # the busy condition's CPU hogs: twice the client's CPUs
	local n=0 part
	for part in ${CLI_CPUS//,/ }; do
		case "$part" in
		*-*) n=$((n + ${part#*-} - ${part%-*} + 1)) ;;
		*) n=$((n + 1)) ;;
		esac
	done
	echo $((2 * n))
}

plan_args() { # RATE -> 800 px strokes at the same cursor speed for every rate
	case "$1" in
	1000) echo "--rate 1000 --dx 1 --events 800" ;;
	125) echo "--rate 125 --dx 8 --events 100" ;;
	*) echo "unsupported rate $1" >&2; exit 2 ;;
	esac
}

one_run() { # TOOL COND RATE N
	local t=$1 cond=$2 rate=$3 n=$4 s=fbench-$1-srv c=fbench-$1-cli inj dir x
	inj=$(injector "$t")
	dir="$OUT/${t}__${cond}__${rate}__${n}"
	ensure_remote "$t" || return 1
	mkdir -p "$dir"
	cat /proc/loadavg >"$dir/load-before.txt"
	x=$(client_x $c)
	docker exec -d $c chrt -f 50 observe-x11 /tmp/observe.txt
	sleep 0.3
	# shellcheck disable=SC2046
	docker exec $s chrt -f 50 $inj run --out /tmp/inject.txt --strokes 10 --pause-ms 300 \
		--lead-px $((START_X - x)) $(plan_args "$rate")
	sleep 1
	docker exec $c pkill -TERM -x observe-x11
	sleep 0.3
	docker cp -q $s:/tmp/inject.txt "$dir/inject.txt"
	docker cp -q $c:/tmp/observe.txt "$dir/observe.txt"
	cat /proc/loadavg >"$dir/load-after.txt"
}

noisy() { # RUN_DIR COND: true when the load after the run was twice the
	# gate, not counting the busy condition's own CPU hogs
	[ "$QUIET_LOAD" = 0 ] && return 1
	[ -f "$1/load-after.txt" ] || return 1
	local own=0
	[ "$2" = busy ] && own=$(hogs)
	awk -v q="$QUIET_LOAD" -v own=$own '{ exit !($1 - own >= 2 * q) }' "$1/load-after.txt"
}

wait_quiet() { # COND: the busy condition's own CPU hogs fade slowly from the
	# load average, so they are not counted between busy runs
	[ "$QUIET_LOAD" = 0 ] && return 0
	local i own=0
	[ "$1" = busy ] && own=$(hogs)
	for i in $(seq $((QUIET_MAX_MIN * 12))); do
		awk -v q="$QUIET_LOAD" -v own=$own '{ exit !($1 - own < q) }' /proc/loadavg && return 0
		[ "$i" = 1 ] && log "waiting for the host load ($(cut -d' ' -f1 /proc/loadavg)) to drop below $QUIET_LOAD"
		sleep 5
	done
	log "host load still $(cut -d' ' -f1 /proc/loadavg), running anyway"
}

for t in $TOOLS; do
	log "$t: starting server and client"
	"setup_$t"
done
uname -r >"$OUT/kernel.txt"
sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -1 >"$OUT/cpu.txt"
docker version --format '{{.Server.Version}}' >"$OUT/docker.txt"

# Runs go round robin over the tools so a change in host load hits all of
# them alike.
for cond in $CONDS; do
	for n in $(seq "$RUNS"); do
		for rate in $RATES; do
			for t in $TOOLS; do
				log "$cond run $n/$RUNS at $rate Hz: $t"
				for try in 1 2 3; do
					wait_quiet "$cond"
					condition "$t" "$cond" on
					one_run "$t" "$cond" "$rate" "$n" || log "$t $cond $rate $n failed"
					condition "$t" "$cond" off
					noisy "$OUT/${t}__${cond}__${rate}__${n}" "$cond" || break
					log "host load rose to $(cut -d' ' -f1 /proc/loadavg) during the run, doing it again"
				done
			done
		done
	done
done

for t in $TOOLS; do
	for side in srv cli; do
		docker exec fbench-$t-$side cat /tmp/tool.log >"$OUT/log-$t-$side.txt" 2>/dev/null || true
	done
done
python3 -I "$HERE/analyze.py" "$OUT"
python3 -I "$HERE/chart.py" "$OUT/summary.json" "$OUT/latency.svg"
log "results in $OUT"
