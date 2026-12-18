// Test helper for the client's GNOME test. It draws nothing. It exports
// org.kvmtest.Probe on the session bus:
//   Pointer()  "X Y MODS": the pointer in stage coordinates and the
//              Clutter modifier mask (Shift 1, Control 4)
//   Windows()  JSON list of windows with their frame rectangles
//   ClipboardTypes()           JSON list of the types the clipboard offers
//   ClipboardGet(MIME)         the clipboard as MIME, base64 ('' if none)
//   ClipboardSet(MIME, BASE64) puts the bytes on the clipboard as MIME
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const IFACE = `<node><interface name="org.kvmtest.Probe">
  <method name="Pointer"><arg type="s" direction="out"/></method>
  <method name="Windows"><arg type="s" direction="out"/></method>
  <method name="ClipboardTypes"><arg type="s" direction="out"/></method>
  <method name="ClipboardGet">
    <arg type="s" direction="in"/><arg type="s" direction="out"/>
  </method>
  <method name="ClipboardSet">
    <arg type="s" direction="in"/><arg type="s" direction="in"/>
  </method>
</interface></node>`;

class Service {
    Pointer() {
        const [x, y, mods] = global.get_pointer();
        return `${x} ${y} ${mods}`;
    }

    Windows() {
        return JSON.stringify(global.get_window_actors().map(a => {
            const w = a.meta_window;
            const r = w.get_frame_rect();
            return {title: w.get_title() ?? '', x: r.x, y: r.y, w: r.width, h: r.height,
                focus: w.has_focus(), wmclass: w.get_wm_class() ?? ''};
        }));
    }

    ClipboardTypes() {
        return JSON.stringify(St.Clipboard.get_default().get_mimetypes(St.ClipboardType.CLIPBOARD));
    }

    ClipboardGetAsync([mime], invocation) {
        St.Clipboard.get_default().get_content(St.ClipboardType.CLIPBOARD, mime, (_c, bytes) => {
            const data = bytes?.get_data();
            const b64 = data && data.length ? GLib.base64_encode(data) : '';
            invocation.return_value(new GLib.Variant('(s)', [b64]));
        });
    }

    ClipboardSet(mime, b64) {
        St.Clipboard.get_default().set_content(St.ClipboardType.CLIPBOARD, mime,
            new GLib.Bytes(GLib.base64_decode(b64)));
    }
}

export default class KvmTest extends Extension {
    enable() {
        this._impl = Gio.DBusExportedObject.wrapJSObject(IFACE, new Service());
        this._impl.export(Gio.DBus.session, '/org/kvmtest/Probe');
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, 'org.kvmtest.Probe',
            Gio.BusNameOwnerFlags.NONE, null, null);
    }

    disable() {
        Gio.bus_unown_name(this._name);
        this._impl.unexport();
    }
}
