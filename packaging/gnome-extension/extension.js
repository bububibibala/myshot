import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

const DBUS_IFACE = `
<node>
  <interface name="org.myshot.GnomeHelper">
    <method name="Ping">
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="GetWindows">
      <arg type="s" direction="out" name="windows_json"/>
    </method>
    <method name="GetPointer">
      <arg type="i" direction="out" name="x"/>
      <arg type="i" direction="out" name="y"/>
    </method>
    <method name="ActivateWindowAt">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="b" direction="out" name="activated"/>
    </method>
    <method name="SetPinHint">
      <arg type="s" direction="in" name="title"/>
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
  </interface>
</node>
`;

export default class MyShotHelperExtension extends Extension {
    enable() {
        this._pinHints = new Map();
        this._winCreatedId = global.display.connect('window-created', (_display, win) => {
            this._maybeApplyPinHint(win);
        });

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/myshot/GnomeHelper');
        this._nameId = Gio.DBus.session.own_name(
            'org.myshot.GnomeHelper',
            Gio.BusNameOwnerFlags.REPLACE,
            null,
            null
        );
    }

    disable() {
        if (this._winCreatedId) {
            global.display.disconnect(this._winCreatedId);
            this._winCreatedId = 0;
        }
        if (this._dbus) {
            this._dbus.unexport();
            this._dbus = null;
        }
        if (this._nameId) {
            Gio.DBus.session.unown_name(this._nameId);
            this._nameId = 0;
        }
        if (this._pinHints) {
            this._pinHints.clear();
            this._pinHints = null;
        }
    }

    _visibleNormalWindowsTopToBottom() {
        const activeWs = global.workspace_manager.get_active_workspace();
        const actors = global.get_window_actors();
        const candidates = [];
        for (const actor of actors) {
            const win = actor.get_meta_window();
            if (!win || win.minimized || !win.showing_on_its_workspace())
                continue;
            const wtype = win.get_window_type();
            if (wtype !== Meta.WindowType.NORMAL && wtype !== Meta.WindowType.DIALOG)
                continue;
            if (!win.is_on_all_workspaces() && win.get_workspace() !== activeWs)
                continue;
            const wmClass = (win.get_wm_class() || '').toLowerCase();
            if (wmClass === 'myshot-ui' || wmClass === 'myshot')
                continue;
            candidates.push(win);
        }
        // sort_windows_by_stacking 返回自底向上顺序，反转得到自顶向下 Z-order
        const sorted = global.display.sort_windows_by_stacking(candidates);
        sorted.reverse();
        return sorted;
    }

    _maybeApplyPinHint(win) {
        if (!win || !this._pinHints || this._pinHints.size === 0)
            return;

        const now = GLib.get_monotonic_time();
        for (const [k, v] of this._pinHints.entries()) {
            if (now - v.createdUs > 8_000_000)
                this._pinHints.delete(k);
        }

        const tryApply = () => {
            const title = win.get_title() || '';
            const hint = this._pinHints?.get(title);
            if (!hint)
                return false;
            this._pinHints.delete(title);
            GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
                try {
                    win.make_above();
                    if (hint.x >= 0 && hint.y >= 0)
                        win.move_frame(false, hint.x, hint.y);
                } catch (_e) {
                }
                return GLib.SOURCE_REMOVE;
            });
            return true;
        };

        if (!tryApply()) {
            const sigId = win.connect('notify::title', () => {
                if (tryApply())
                    win.disconnect(sigId);
            });
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, 3000, () => {
                try {
                    win.disconnect(sigId);
                } catch (_e) {
                }
                return GLib.SOURCE_REMOVE;
            });
        }
    }

    Ping() {
        return true;
    }

    GetWindows() {
        const list = this._visibleNormalWindowsTopToBottom().map(win => {
            const rect = win.get_frame_rect();
            return {
                id: win.get_id(),
                x: Math.round(rect.x),
                y: Math.round(rect.y),
                w: Math.max(0, Math.round(rect.width)),
                h: Math.max(0, Math.round(rect.height)),
                title: win.get_title() || '',
                wm_class: win.get_wm_class() || '',
            };
        });
        return JSON.stringify(list);
    }

    GetPointer() {
        const [x, y] = global.get_pointer();
        return [Math.round(x), Math.round(y)];
    }

    ActivateWindowAt(x, y) {
        const list = this._visibleNormalWindowsTopToBottom();
        for (const win of list) {
            const r = win.get_frame_rect();
            if (x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height) {
                win.activate(global.get_current_time());
                return true;
            }
        }
        return false;
    }

    SetPinHint(title, x, y) {
        if (!title)
            return false;
        this._pinHints.set(title, {
            x,
            y,
            createdUs: GLib.get_monotonic_time(),
        });
        return true;
    }
}
