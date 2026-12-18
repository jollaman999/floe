/* Injects relative mouse motion on an X11 display through XTEST.
 *
 *   inject-x11 cross            push the pointer over the right edge
 *   inject-x11 run --out FILE [--rate R --dx D --events N --strokes S
 *                  --pause-ms P --lead-px L]
 */
#include "plan.h"
#include <X11/Xlib.h>
#include <X11/extensions/XTest.h>

static Display *dpy;

static int move(int dx, int dy)
{
	XTestFakeRelativeMotionEvent(dpy, dx, dy, CurrentTime);
	XFlush(dpy);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: inject-x11 cross | run --out FILE ...\n");
		return 2;
	}
	dpy = XOpenDisplay(NULL);
	if (!dpy) { fprintf(stderr, "cannot open display\n"); return 1; }
	int ev, er, maj, min;
	if (!XTestQueryExtension(dpy, &ev, &er, &maj, &min)) {
		fprintf(stderr, "no XTEST\n");
		return 1;
	}
	if (!strcmp(argv[1], "cross")) {
		int w = DisplayWidth(dpy, DefaultScreen(dpy));
		int h = DisplayHeight(dpy, DefaultScreen(dpy));
		XTestFakeMotionEvent(dpy, DefaultScreen(dpy), w - 40, h / 2, CurrentTime);
		XFlush(dpy);
		uint64_t t = now_ns();
		for (int i = 0; i < 20; i++) {
			t += 10000000ull;
			sleep_until(t);
			move(4, 0);
		}
		XCloseDisplay(dpy);
		return 0;
	}
	if (!strcmp(argv[1], "run")) {
		struct plan p;
		if (parse_plan(argc - 1, argv + 1, &p)) return 2;
		int rc = run_plan(&p, move);
		XCloseDisplay(dpy);
		return rc;
	}
	fprintf(stderr, "unknown command %s\n", argv[1]);
	return 2;
}
