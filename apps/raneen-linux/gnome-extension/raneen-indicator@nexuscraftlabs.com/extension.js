// Raneen Indicator — the floating pill shown while Raneen listens.
//
// Why an extension exists at all is in apps/raneen-linux/src/indicator.rs:
// on GNOME Wayland only the shell can draw above every window without taking
// keyboard focus, and taking focus would swallow the text Raneen types.
//
// This file draws and nothing else. It listens for one D-Bus signal from the
// running app and never calls back, so it cannot change what Raneen does; with
// the app closed it sits idle, and with the extension off the app works as
// before.
//
//   com.nexuscraftlabs.Raneen  /com/nexuscraftlabs/Raneen/Indicator
//     com.nexuscraftlabs.Raneen.Indicator.Update (s state, s text, d level)

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const BUS_NAME = 'com.nexuscraftlabs.Raneen';
const OBJECT_PATH = '/com/nexuscraftlabs/Raneen/Indicator';
const INTERFACE = 'com.nexuscraftlabs.Raneen.Indicator';

// The bars' shape: tallest in the middle, so a voice reads as a swell.
const BAR_WEIGHTS = [0.45, 0.75, 1.0, 0.75, 0.45];
const BAR_MIN = 4;
const BAR_MAX = 24;

// How long the red error mark stays before the pill fades.
const ERROR_MS = 2200;

class Pill {
    constructor(iconPath) {
        // reactive: false means the pill is never picked for input: clicks
        // pass to the window under it, and it can never take focus.
        this.actor = new St.BoxLayout({
            style_class: 'raneen-pill',
            reactive: false,
            can_focus: false,
            visible: false,
            opacity: 0,
        });

        const mark = new St.Bin({
            style_class: 'raneen-mark',
            y_align: Clutter.ActorAlign.CENTER,
        });
        mark.set_child(new St.Icon({
            gicon: Gio.FileIcon.new(Gio.File.new_for_path(iconPath)),
            style_class: 'raneen-mark-icon',
            x_align: Clutter.ActorAlign.CENTER,
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this.actor.add_child(mark);

        this._bars = new St.BoxLayout({
            style_class: 'raneen-bars',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._barActors = BAR_WEIGHTS.map(() => {
            const bar = new St.Widget({
                style_class: 'raneen-bar',
                y_align: Clutter.ActorAlign.CENTER,
            });
            this._bars.add_child(bar);
            return bar;
        });
        this.actor.add_child(this._bars);
        // No text, by the user's choice: the mark and the bars say
        // everything, and words on screen are words anyone nearby can read.
        // The signal's `text` argument is accepted and ignored.

        // Added straight to uiGroup, above the windows, the way GNOME's own
        // OSDs (volume, brightness) attach themselves. Not addTopChrome():
        // chrome is tracked for the input region and struts, which a
        // non-reactive overlay wants no part of — and its parameters change
        // between releases (GNOME 50 rejects `affectsInputRegion`).
        Main.uiGroup.add_child(this.actor);

        this._state = 'idle';
        // True from the start of the fade-in until the fade-out begins. The
        // entrance must run once per appearance: level updates arrive every
        // 80 ms, inside the 160 ms fade, and restarting it on each one made
        // the pill bounce for as long as anyone spoke.
        this._shown = false;
        this._hideId = 0;
        this._waveId = 0;
        this._phase = 0;
    }

    update(state, _text, level) {
        switch (state) {
        case 'listening':
            this._stopWave();
            this._setClass(null);
            this._bars.show();
            this._setLevel(level);
            this._show();
            break;
        case 'thinking':
            this._setClass(null);
            this._bars.show();
            this._startWave();
            this._show();
            break;
        case 'error':
            this._stopWave();
            this._setClass('error');
            this._bars.hide();
            this._show();
            this._hideAfter(ERROR_MS);
            break;
        default:
            // `idle`, and `done` from older app versions: the text is being
            // typed where the user is looking, so the pill simply leaves. An
            // error mark keeps its own time on screen.
            if (this._state !== 'error')
                this._hideAfter(200);
            this._stopWave();
        }
        if (state !== 'idle')
            this._state = state;
        this._place();
    }

    hideNow() {
        this._state = 'idle';
        this._hideAfter(0);
    }

    destroy() {
        this._stopWave();
        this._cancelHide();
        this.actor.destroy();
        this.actor = null;
    }

    _setClass(name) {
        for (const c of ['error'])
            this.actor.remove_style_class_name(c);
        if (name)
            this.actor.add_style_class_name(name);
    }

    _setLevel(level) {
        const l = Math.max(0, Math.min(1, level || 0));
        this._phase += 0.9;
        this._barActors.forEach((bar, i) => {
            // A little per-bar movement so a steady level still looks alive.
            const jitter = 0.82 + 0.18 * Math.sin(this._phase + i * 1.7);
            const h = BAR_MIN + (BAR_MAX - BAR_MIN) * l * BAR_WEIGHTS[i] * jitter;
            bar.ease({
                height: Math.round(h),
                duration: 90,
                mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            });
        });
    }

    _startWave() {
        if (this._waveId)
            return;
        this._waveId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 70, () => {
            this._phase += 0.55;
            this._barActors.forEach((bar, i) => {
                const h = BAR_MIN + 7 * (0.5 + 0.5 * Math.sin(this._phase - i * 0.8));
                bar.set_height(Math.round(h));
            });
            return GLib.SOURCE_CONTINUE;
        });
    }

    _stopWave() {
        if (this._waveId) {
            GLib.source_remove(this._waveId);
            this._waveId = 0;
        }
    }

    _show() {
        this._cancelHide();
        if (this._shown)
            return;
        this._shown = true;
        this.actor.remove_all_transitions();
        this.actor.visible = true;
        this.actor.translation_y = 10;
        this._place();
        this.actor.ease({
            opacity: 255,
            translation_y: 0,
            duration: 160,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
        });
    }

    _hideAfter(ms) {
        this._cancelHide();
        this._hideId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
            this._hideId = 0;
            this._state = 'idle';
            this._shown = false;
            this._stopWave();
            this.actor.ease({
                opacity: 0,
                translation_y: 6,
                duration: 220,
                mode: Clutter.AnimationMode.EASE_IN_QUAD,
                onComplete: () => {
                    if (this.actor && this._state === 'idle')
                        this.actor.visible = false;
                },
            });
            return GLib.SOURCE_REMOVE;
        });
    }

    _cancelHide() {
        if (this._hideId) {
            GLib.source_remove(this._hideId);
            this._hideId = 0;
        }
    }

    // Bottom centre of the monitor you are working on, above the dock — near
    // enough to the text to be seen, far enough not to cover it.
    _place() {
        // Called on every update; recompute only when the size or monitor
        // changed, so a pill whose text is steady never moves at all.
        const index = global.display.get_current_monitor();
        const area = Main.layoutManager.getWorkAreaForMonitor(index);
        const [, width] = this.actor.get_preferred_width(-1);
        const [, height] = this.actor.get_preferred_height(width);
        const x = Math.round(area.x + (area.width - width) / 2);
        const y = Math.round(area.y + area.height - height - Math.max(48, area.height * 0.07));
        if (this.actor.x !== x || this.actor.y !== y)
            this.actor.set_position(x, y);
    }
}

export default class RaneenIndicator extends Extension {
    enable() {
        this._pill = new Pill(`${this.path}/raneen-symbolic.svg`);
        this._subscription = Gio.DBus.session.signal_subscribe(
            BUS_NAME, INTERFACE, 'Update', OBJECT_PATH, null,
            Gio.DBusSignalFlags.NONE,
            (_connection, _sender, _path, _iface, _signal, parameters) => {
                const [state, text, level] = parameters.deepUnpack();
                this._pill?.update(state, text, level);
            });
        // If Raneen quits or crashes mid-turn, do not leave a pill on screen
        // saying it is listening.
        this._watch = Gio.bus_watch_name(
            Gio.BusType.SESSION, BUS_NAME, Gio.BusNameWatcherFlags.NONE,
            null, () => this._pill?.hideNow());
    }

    disable() {
        if (this._subscription) {
            Gio.DBus.session.signal_unsubscribe(this._subscription);
            this._subscription = 0;
        }
        if (this._watch) {
            Gio.bus_unwatch_name(this._watch);
            this._watch = 0;
        }
        this._pill?.destroy();
        this._pill = null;
    }
}
