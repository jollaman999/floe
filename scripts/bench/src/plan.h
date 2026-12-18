/* Shared by the two injectors: the motion plan, the clock and the log.
 *
 * A run is a lead-in (not measured, it brings the client cursor to where the
 * first stroke starts) and then STROKES strokes of EVENTS motion
 * events each, DX pixels apart along x, at RATE events per second. Strokes
 * alternate right and left so the cursor stays on the client screen, and a
 * pause between strokes lets every tool drain before the direction turns.
 * Every measured event is logged as "seq stroke index dir dx t_ns", t_ns being
 * CLOCK_MONOTONIC just before the event is handed to the display server.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

struct plan {
	int rate;      /* events per second */
	int dx;        /* pixels per event */
	int events;    /* events per stroke */
	int strokes;
	int pause_ms;  /* between strokes */
	int lead_px;   /* lead-in before the first stroke, negative is left */
	const char *out;
};

static inline uint64_t now_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static inline void sleep_until(uint64_t t)
{
	struct timespec ts = { .tv_sec = t / 1000000000ull, .tv_nsec = t % 1000000000ull };
	while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, NULL) == EINTR)
		;
}

static int parse_plan(int argc, char **argv, struct plan *p)
{
	*p = (struct plan){ .rate = 1000, .dx = 1, .events = 800, .strokes = 10,
			    .pause_ms = 300, .lead_px = 500, .out = NULL };
	for (int i = 1; i + 1 < argc; i += 2) {
		const char *k = argv[i], *v = argv[i + 1];
		if (!strcmp(k, "--rate")) p->rate = atoi(v);
		else if (!strcmp(k, "--dx")) p->dx = atoi(v);
		else if (!strcmp(k, "--events")) p->events = atoi(v);
		else if (!strcmp(k, "--strokes")) p->strokes = atoi(v);
		else if (!strcmp(k, "--pause-ms")) p->pause_ms = atoi(v);
		else if (!strcmp(k, "--lead-px")) p->lead_px = atoi(v);
		else if (!strcmp(k, "--out")) p->out = v;
		else { fprintf(stderr, "unknown option %s\n", k); return -1; }
	}
	if (!p->out || p->rate <= 0 || p->dx <= 0 || p->events <= 0) {
		fprintf(stderr, "need --out FILE and positive --rate --dx --events\n");
		return -1;
	}
	return 0;
}

/* Runs the plan; move(dx, dy) hands one relative motion to the display
 * server and returns 0 on success. */
static int run_plan(const struct plan *p, int (*move)(int dx, int dy))
{
	FILE *f = fopen(p->out, "w");
	if (!f) { perror(p->out); return 1; }
	uint64_t period = 1000000000ull / (uint64_t)p->rate;

	/* Lead-in to the stroke start (either way): 5 px every 5 ms, then
	 * let it settle. */
	uint64_t t = now_ns();
	int lead = p->lead_px < 0 ? -p->lead_px : p->lead_px;
	int step = p->lead_px < 0 ? -5 : 5;
	for (int moved = 0; moved + 5 <= lead; moved += 5) {
		t += 5000000ull;
		sleep_until(t);
		if (move(step, 0)) return 1;
	}
	t += 700000000ull;
	sleep_until(t);

	long seq = 0;
	fprintf(f, "# rate=%d dx=%d events=%d strokes=%d pause_ms=%d\n",
		p->rate, p->dx, p->events, p->strokes, p->pause_ms);
	for (int s = 0; s < p->strokes; s++) {
		int dir = (s % 2 == 0) ? 1 : -1;
		for (int j = 1; j <= p->events; j++) {
			t += period;
			sleep_until(t);
			uint64_t at = now_ns();
			if (move(dir * p->dx, 0)) return 1;
			fprintf(f, "%ld %d %d %d %d %llu\n", seq++, s, j, dir, p->dx,
				(unsigned long long)at);
		}
		t += (uint64_t)p->pause_ms * 1000000ull;
		sleep_until(t);
	}
	fclose(f);
	return 0;
}
