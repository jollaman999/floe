/* Injects relative mouse motion into a wlroots compositor (Sway) through the
 * wlr virtual pointer protocol, the same plan as inject-x11.
 *
 *   inject-wl hold              keep a virtual pointer until killed
 *   inject-wl cross
 *   inject-wl run --out FILE [...]
 *
 * A headless Sway has no input devices; the seat has a pointer only while a
 * virtual pointer exists, and the pointer lock a capture tool holds is let
 * go when the seat loses its pointer. "hold" keeps one for the whole run,
 * as the always-present XTEST pointer does on X11.
 */
#include "plan.h"
#include <wayland-client.h>
#include "vptr.h"

static struct wl_display *display;
static struct wl_seat *seat;
static struct zwlr_virtual_pointer_manager_v1 *manager;
static struct zwlr_virtual_pointer_v1 *pointer;

static void global(void *data, struct wl_registry *reg, uint32_t name,
		   const char *iface, uint32_t version)
{
	(void)data;
	if (!strcmp(iface, wl_seat_interface.name) && !seat)
		seat = wl_registry_bind(reg, name, &wl_seat_interface, 1);
	else if (!strcmp(iface, zwlr_virtual_pointer_manager_v1_interface.name))
		manager = wl_registry_bind(reg, name,
					   &zwlr_virtual_pointer_manager_v1_interface, 1);
	(void)version;
}

static void global_remove(void *data, struct wl_registry *reg, uint32_t name)
{
	(void)data; (void)reg; (void)name;
}

static const struct wl_registry_listener registry_listener = { global, global_remove };

static int move(int dx, int dy)
{
	uint32_t ms = (uint32_t)(now_ns() / 1000000ull);
	zwlr_virtual_pointer_v1_motion(pointer, ms, wl_fixed_from_int(dx), wl_fixed_from_int(dy));
	zwlr_virtual_pointer_v1_frame(pointer);
	if (wl_display_flush(display) < 0) { perror("wl_display_flush"); return 1; }
	return 0;
}

int main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: inject-wl cross | run --out FILE ...\n");
		return 2;
	}
	display = wl_display_connect(NULL);
	if (!display) { fprintf(stderr, "cannot connect to the Wayland display\n"); return 1; }
	struct wl_registry *reg = wl_display_get_registry(display);
	wl_registry_add_listener(reg, &registry_listener, NULL);
	wl_display_roundtrip(display);
	if (!manager || !seat) {
		fprintf(stderr, "compositor has no wlr virtual pointer manager or seat\n");
		return 1;
	}
	pointer = zwlr_virtual_pointer_manager_v1_create_virtual_pointer(manager, seat);
	wl_display_roundtrip(display);

	int rc = 2;
	if (!strcmp(argv[1], "hold")) {
		while (wl_display_dispatch(display) >= 0)
			;
		return 0;
	}
	if (!strcmp(argv[1], "cross")) {
		/* Off the right edge first: a capture surface there only sees the
		 * pointer when it enters. */
		uint64_t t = now_ns();
		for (int i = 0; i < 20 && (rc = move(-15, 0)) == 0; i++) {
			t += 5000000ull;
			sleep_until(t);
		}
		for (int i = 0; i < 60 && rc == 0 && (rc = move(40, 0)) == 0; i++) {
			t += 10000000ull;
			sleep_until(t);
		}
	} else if (!strcmp(argv[1], "run")) {
		struct plan p;
		if (parse_plan(argc - 1, argv + 1, &p)) return 2;
		rc = run_plan(&p, move);
	} else {
		fprintf(stderr, "unknown command %s\n", argv[1]);
	}
	wl_display_roundtrip(display);
	zwlr_virtual_pointer_v1_destroy(pointer);
	wl_display_disconnect(display);
	return rc;
}
