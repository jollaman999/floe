/* Passive observer on the client display: logs every pointer position change
 * as "t_ns x y", t_ns being CLOCK_MONOTONIC when the event was read.
 *
 * It selects XInput 2 motion events of all master devices on the root
 * window, which sees the moves whether a tool injects them absolutely or
 * relatively, and does not grab or change anything. Runs until SIGTERM or
 * SIGINT.
 *
 *   observe-x11 OUTFILE
 */
#define _GNU_SOURCE
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <X11/Xlib.h>
#include <X11/extensions/XInput2.h>

static volatile sig_atomic_t stop;

static void on_signal(int sig) { (void)sig; stop = 1; }

static uint64_t now_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

int main(int argc, char **argv)
{
	if (argc != 2) { fprintf(stderr, "usage: observe-x11 OUTFILE\n"); return 2; }
	FILE *f = fopen(argv[1], "w");
	if (!f) { perror(argv[1]); return 1; }
	static char buf[1 << 22];
	setvbuf(f, buf, _IOFBF, sizeof buf);

	Display *dpy = XOpenDisplay(NULL);
	if (!dpy) { fprintf(stderr, "cannot open display\n"); return 1; }
	int opcode, ev, er, maj = 2, min = 2;
	if (!XQueryExtension(dpy, "XInputExtension", &opcode, &ev, &er) ||
	    XIQueryVersion(dpy, &maj, &min) != Success) {
		fprintf(stderr, "no XInput 2\n");
		return 1;
	}
	Window root = DefaultRootWindow(dpy);
	unsigned char m[XIMaskLen(XI_LASTEVENT)] = { 0 };
	XISetMask(m, XI_Motion);
	XIEventMask mask = { .deviceid = XIAllMasterDevices, .mask_len = sizeof m, .mask = m };
	XISelectEvents(dpy, root, &mask, 1);

	/* The starting position, so the analysis knows where the cursor was. */
	Window r, c;
	int rx, ry, wx, wy;
	unsigned int b;
	XQueryPointer(dpy, root, &r, &c, &rx, &ry, &wx, &wy, &b);
	fprintf(f, "%llu %d %d\n", (unsigned long long)now_ns(), rx, ry);
	XFlush(dpy);

	struct sigaction sa = { .sa_handler = on_signal };
	sigaction(SIGTERM, &sa, NULL);
	sigaction(SIGINT, &sa, NULL);

	struct pollfd pfd = { .fd = ConnectionNumber(dpy), .events = POLLIN };
	int lastx = rx, lasty = ry;
	while (!stop) {
		if (!XPending(dpy)) {
			if (poll(&pfd, 1, 50) <= 0)
				continue;
		}
		while (XPending(dpy)) {
			XEvent e;
			XNextEvent(dpy, &e);
			uint64_t t = now_ns();
			if (e.xcookie.type != GenericEvent || e.xcookie.extension != opcode ||
			    !XGetEventData(dpy, &e.xcookie))
				continue;
			if (e.xcookie.evtype == XI_Motion) {
				XIDeviceEvent *d = e.xcookie.data;
				int x = (int)d->root_x, y = (int)d->root_y;
				if (x != lastx || y != lasty) {
					fprintf(f, "%llu %d %d\n", (unsigned long long)t, x, y);
					lastx = x;
					lasty = y;
				}
			}
			XFreeEventData(dpy, &e.xcookie);
		}
	}
	fclose(f);
	XCloseDisplay(dpy);
	return 0;
}
