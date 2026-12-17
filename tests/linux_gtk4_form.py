#!/usr/bin/env python3
"""Throwaway GTK 4 canvas window for tests/linux_desktop.rs.

GTK 4 reads pointer input through XInput 2 only and drops events another client sends it with
XSendEvent, so it shows whether a stroke really arrived. One yellow canvas fills the window; every
press, release and move on it is written to --log ("down Left x,y", "up Left x,y moves=N").
"""
import argparse
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--title", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--x", type=int, default=0)
    parser.add_argument("--y", type=int, default=0)
    parser.add_argument("--width", type=int, default=640)
    parser.add_argument("--height", type=int, default=520)
    args = parser.parse_args()

    def note(line):
        with open(args.log, "a", encoding="utf-8") as fh:
            fh.write(f"{line}\n")

    names = {1: "Left", 2: "Middle", 3: "Right"}
    state = {"moves": 0, "down": False}
    strokes = []

    def draw(_area, cr, _w, _h):
        cr.set_source_rgb(250 / 255.0, 240 / 255.0, 0.0)
        cr.paint()
        cr.set_source_rgb(16 / 255.0, 32 / 255.0, 144.0 / 255.0)
        cr.set_line_width(4.0)
        for pts in strokes:
            if len(pts) >= 2:
                cr.move_to(*pts[0])
                for p in pts[1:]:
                    cr.line_to(*p)
                cr.stroke()

    def on_activate(app):
        win = Gtk.ApplicationWindow(application=app, title=args.title)
        win.set_default_size(args.width, args.height)
        area = Gtk.DrawingArea()
        area.set_content_width(args.width)
        area.set_content_height(args.height)
        area.set_draw_func(draw)

        click = Gtk.GestureClick()
        click.set_button(0)

        def pressed(gesture, _n, x, y):
            state["moves"] = 0
            state["down"] = True
            strokes.append([(x, y)])
            note(f"down {names.get(gesture.get_current_button(), 'Other')} {int(x)},{int(y)}")
            area.queue_draw()

        def released(gesture, _n, x, y):
            state["down"] = False
            note(f"up {names.get(gesture.get_current_button(), 'Other')} {int(x)},{int(y)} moves={state['moves']}")

        click.connect("pressed", pressed)
        click.connect("released", released)
        area.add_controller(click)

        motion = Gtk.EventControllerMotion()

        def moved(_c, x, y):
            if state["down"] and strokes:
                state["moves"] += 1
                strokes[-1].append((x, y))
                area.queue_draw()

        motion.connect("motion", moved)
        area.add_controller(motion)

        win.set_child(area)
        win.present()
        GLib.timeout_add(300, lambda: (note("ready"), False)[1])

    app = Gtk.Application(application_id="dev.deskcrew.test.gtk4")
    app.connect("activate", on_activate)
    return app.run([sys.argv[0]])


if __name__ == "__main__":
    sys.exit(main())
