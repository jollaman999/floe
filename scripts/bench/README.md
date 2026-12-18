# Cursor latency benchmark

Measures how long a mouse move on the server takes to show up as a cursor move
on the client, for Floe, Deskflow and Lan Mouse, on one machine, in throwaway
Docker containers. It draws the chart in `docs/latency.svg`.

```sh
scripts/bench/run.sh                       # everything, about 25 minutes
scripts/bench/run.sh --tools "floe deskflow" --conds clean --rates 1000 --runs 3
```

Needs Docker and Python 3 on the host, and network access the first time (the
image downloads the release builds). Results go to `target/bench/<time>/`:
one folder per run with the raw `inject.txt` and `observe.txt`, the tool logs,
the versions, `summary.json` and `latency.svg`. Copy the SVG to
`docs/latency.svg` to update the README chart.

Options: `--tools` (`floe deskflow lanmouse`), `--conds` (`clean lossy busy`),
`--rates` (`1000 125`), `--runs N` (5), `--out DIR`, `--no-build`, `--keep`
to leave the containers up for a look, `--srv-cpus` (`2,3`) and `--cli-cpus`
(`4,5`) for the CPUs the server and client containers are pinned to, and
`--quiet-load L` (3) with
`--quiet-max-min M` (30): before each run, wait up to M minutes for the
host's 1-minute load average to drop below L (0 does not wait), and do a run
again (up to 3 times) when the load after it is 2L or more. In the `busy`
condition the CPU hogs it starts are taken off the load first. The load
before and after each run is kept in its folder and in `summary.json`.

## Fairness rules

- **Same machine, same setup for every tool.** Each tool gets one server and
  one client container from the same image (Ubuntu 26.04), on one Docker
  bridge network. All server containers are pinned to the same CPUs
  (`--srv-cpus`) and all client containers to other ones (`--cli-cpus`).
  All three pairs run at once and the runs
  go round robin over the tools, so a change in host load hits every tool
  alike. Only the measured tool gets input.
- **Official releases only, default settings.** Floe from its GitHub release,
  Deskflow from its Ubuntu 26.04 package, Lan Mouse from its Linux release
  binary, each checked against a pinned SHA-256 in the `Dockerfile`. Settings
  stay at their defaults except what is needed to connect: the server and
  client names, the client's address and side, and the pairing. Encryption is
  on where it is the default: Floe's pairing secret (a new throwaway one each
  time), Deskflow's TLS with peer fingerprint checks (each side trusts the
  other's certificate, as accepting both in the GUI does), Lan Mouse's DTLS
  (the receiving side authorizes the sender's certificate fingerprint).
- **The same input for every tool.** A scripted mouse on the server's display
  moves the cursor in strokes of 800 px along x, 10 strokes per run, right and
  left in turn, with 300 ms between strokes. At 1000 Hz that is 800 events of
  1 px per stroke; at 125 Hz (the classic USB rate) 100 events of 8 px, so the
  cursor speed (1000 px/s) is the same. Pointer acceleration is off on every
  display. The injector runs at real-time priority so the events go out on
  time (a normal process here woke up to 3 ms late).
- **The same display server on the client for every tool**: X11 (Xvfb,
  1920x1080). The server side is X11 (Xvfb, 1920x1080) and the motions go in
  through XTEST, for Floe and Deskflow.
- **Lan Mouse's server ran on a different display server.** Lan Mouse cannot
  capture input on X11 (its README: X11 is the receiving side only), so its
  server is a headless Sway (wlroots, Wayland, 1920x1080) with its
  layer-shell capture, and the same motions go in through a wlr virtual
  pointer. A second virtual pointer is held for the whole run so the seat
  always has a pointer, as the XTEST pointer always exists on X11. The
  sending side's own emulation backend (for input that would come back to
  it) is set to `dummy`: its default wlroots backend waits for a seat
  keyboard, which a headless Sway with no devices never has, and blocks Lan
  Mouse from starting. That backend is not on the measured path.

## What is measured

The injector logs `CLOCK_MONOTONIC` just before handing each motion to the
display server. On the client, a passive observer selects XInput 2 motion
events on the root window (it grabs nothing) and logs the time and the cursor
position of every move; it also runs at real-time priority, so a busy client
delays the tool and its display server but not the stopwatch. Both containers
run on the same kernel, so both clocks are the same clock.

Each stroke starts where the client cursor rests before it. Event j of the
stroke should bring the cursor to `start + direction * j * dx`; its latency is
the time from injecting it to the first observed cursor position at or past
that point. A tool that merges several moves into one is measured by when the
merged move lands. An event whose position is never reached before the next
stroke starts did not arrive.

Lost packets show up differently by protocol, and the numbers keep that.
Deskflow sends positions over TCP, so a lost packet is sent again and shows
up as delay. Floe sends absolute positions over UDP, so the next one makes
up for a lost one; when the last one before a pause is lost, the cursor
rests a few pixels short. The next stroke then starts where Floe meant the
cursor to be (the analysis moves a stroke's start along when the cursor is
ever further along than the moves injected so far allow; `rebased_strokes`
counts these). Lan Mouse sends relative moves over UDP, so a lost move is
gone: the cursor stays that many pixels behind for the rest of the stroke,
every later event of the stroke reaches its position late, and the last
ones never do. That lag is what a user sees, so it counts as latency, and
the events that never arrive are counted as such. For each tool, condition and rate the events of
all runs are pooled and the report gives the median, 95th and 99th
percentile, maximum, and how many events arrived. Each stroke is also checked
to end 800 px from where it began (`reach_min` in `summary.json`), which
shows that every tool maps the moves 1:1.

## Conditions

- `clean`: the bridge as it is.
- `lossy`: `tc netem delay 2ms 2ms loss 1%` on both containers' interface, so
  both directions lose 1% of packets and get 0 to 4 ms of delay (netem cannot
  delay by less than zero, so 2 ms of jitter also adds 2 ms on average, and
  it can reorder packets).
- `busy`: `stress-ng --cpu N` on the client container, N being twice its
  CPUs (4 for `--cli-cpus 4,5`).

## Caveats

- It is a loopback benchmark: the bridge has no real wire, radio or switch.
  The numbers say what each tool adds, not what a real network does.
- Xvfb has no screen to draw on: the time to show the cursor on a monitor
  (compositing, vsync, scan-out) is not in the numbers, and it is the same
  for every tool.
- Lan Mouse's server side is Wayland, the others' X11 (see above); the client
  side is the same.
- Deskflow and Floe also run on Windows and macOS, and Floe and Deskflow on
  Wayland through portals; none of those are measured here.
- Run it on bare metal. Under WSL2 (a Hyper-V VM) a real-time 1 ms sleep loop
  woke up to 10 ms late, against 0.03 ms on a bare-metal Linux host; that
  stalls the injector and the observer alike and swamps what the tools add.
- Host noise: the containers share the host with whatever else runs there,
  and a busy host shows up first in the tails (a parallel Rust build at load
  40 pushed one tool's 99th percentile from tens to hundreds of
  milliseconds). Run it on a quiet machine, keep `--quiet-load`, and compare
  the spread between runs in `summary.json` (`per_run`).
