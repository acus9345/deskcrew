#!/usr/bin/env python3
"""Throwaway GTK 3 test window for tests/linux_desktop.rs.

Records every button press, text edit, checkbox toggle, combo selection, menu
activation, dialog lifecycle, scroll, and canvas mouse/pen stroke to --log.
"""
import argparse
import os
import sys

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("Pango", "1.0")
gi.require_version("PangoCairo", "1.0")
from gi.repository import Gdk, Gio, GLib, Gtk, Pango, PangoCairo  # noqa: E402


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--title", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--x", type=int, default=120)
    parser.add_argument("--y", type=int, default=80)
    parser.add_argument("--width", type=int, default=640)
    parser.add_argument("--height", type=int, default=520)
    parser.add_argument("--cover-color", default="")
    parser.add_argument("--ocr-banner", default="")
    parser.add_argument("--notify-server", action="store_true")
    return parser.parse_args()


def parse_hex_rgb(spec):
    spec = spec.lstrip("#")
    if len(spec) != 6:
        return (0.0, 0.25, 0.78)
    return (
        int(spec[0:2], 16) / 255.0,
        int(spec[2:4], 16) / 255.0,
        int(spec[4:6], 16) / 255.0,
    )


def button_name(num):
    return {1: "Left", 2: "Middle", 3: "Right"}.get(num, f"Button{num}")


def mods_text(state):
    names = []
    if state & Gdk.ModifierType.SHIFT_MASK:
        names.append("Shift")
    if state & Gdk.ModifierType.CONTROL_MASK:
        names.append("Control")
    if state & Gdk.ModifierType.MOD1_MASK:
        names.append("Alt")
    return ",".join(names) if names else "None"


def main():
    args = parse_args()

    def note(line):
        with open(args.log, "a", encoding="utf-8") as fh:
            fh.write(f"{line}\n")
            fh.flush()

    def named(widget, label):
        acc = widget.get_accessible()
        if acc is not None:
            acc.set_name(label)
        return widget

    win = Gtk.Window(title=args.title)
    win.set_default_size(args.width, args.height)
    win.set_size_request(args.width, args.height)
    if os.environ.get("DISPLAY"):
        win.move(args.x, args.y)

    # Simple solid cover window mode for covered-window tests.
    if args.cover_color:
        rgb = parse_hex_rgb(args.cover_color)
        area = named(Gtk.DrawingArea(), "Cover")
        area.set_size_request(args.width, args.height)

        def draw_cover(_widget, cr):
            cr.set_source_rgb(*rgb)
            cr.paint()
            return False

        # A press that lands here was meant for the window underneath: the tests count them.
        def cover_press(_widget, event):
            note(f"cover press {int(event.x)},{int(event.y)}")
            return False

        area.add_events(Gdk.EventMask.BUTTON_PRESS_MASK)
        area.connect("button-press-event", cover_press)
        area.connect("draw", draw_cover)
        win.add(area)
        win.connect("destroy", Gtk.main_quit)
        win.show_all()
        GLib.idle_add(lambda: (note("ready"), False)[1])
        Gtk.main()
        return

    # Optional stub notification server so `deskcrew notifications` works on a bare bus.
    if args.notify_server:
        notify_xml = (
            '<node><interface name="org.freedesktop.Notifications">'
            '<method name="Notify">'
            '<arg type="s" direction="in"/><arg type="u" direction="in"/>'
            '<arg type="s" direction="in"/><arg type="s" direction="in"/>'
            '<arg type="s" direction="in"/><arg type="as" direction="in"/>'
            '<arg type="a{sv}" direction="in"/><arg type="i" direction="in"/>'
            '<arg type="u" direction="out"/>'
            "</method></interface></node>"
        )

        def on_notify(_conn, _sender, _path, _iface, _method, _params, invocation):
            invocation.return_value(GLib.Variant("(u)", (1,)))

        def on_bus(conn, _name):
            iface = Gio.DBusNodeInfo.new_for_xml(notify_xml).interfaces[0]
            conn.register_object("/org/freedesktop/Notifications", iface, on_notify, None, None)

        try:
            Gio.bus_own_name(
                Gio.BusType.SESSION,
                "org.freedesktop.Notifications",
                Gio.BusNameOwnerFlags.NONE,
                on_bus,
                None,
                None,
            )
        except GLib.Error:
            pass

    vbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
    win.add(vbox)

    # Menu bar: File -> Save, Unavailable (disabled)
    menubar = Gtk.MenuBar()
    file_item = Gtk.MenuItem(label="File")
    file_menu = Gtk.Menu()
    save_item = Gtk.MenuItem(label="Save")
    unavailable_item = Gtk.MenuItem(label="Unavailable")
    unavailable_item.set_sensitive(False)
    file_menu.append(save_item)
    file_menu.append(unavailable_item)
    file_item.set_submenu(file_menu)
    menubar.append(file_item)
    vbox.pack_start(menubar, False, False, 0)

    status = Gtk.Label(label="Ready")
    status.set_xalign(0.0)
    vbox.pack_start(status, False, False, 2)

    def on_save(_item):
        status.set_text("Menu Save")
        note("menu Save")

    save_item.connect("activate", on_save)

    # Buttons row
    btn_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
    vbox.pack_start(btn_row, False, False, 2)

    alpha_btn = Gtk.Button(label="Alpha")
    alpha_btn.connect("clicked", lambda _: (status.set_text("Pressed Alpha"), note("click Alpha")))
    btn_row.pack_start(alpha_btn, False, False, 0)

    beta_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
    btn_row.pack_start(beta_box, False, False, 0)
    beta_holder = [None]

    def make_beta():
        btn = Gtk.Button(label="Beta")
        btn.connect("clicked", lambda _: (status.set_text("Pressed Beta"), note("click Beta")))
        beta_box.pack_start(btn, False, False, 0)
        btn.show()
        beta_holder[0] = btn

    make_beta()

    def on_dialog(_):
        note("dialog open")
        dialog = Gtk.MessageDialog(
            transient_for=win,
            modal=True,
            message_type=Gtk.MessageType.QUESTION,
            buttons=Gtk.ButtonsType.OK,
            text="Are you sure",
        )
        dialog.set_title("Check")

        def on_resp(d, _response):
            note("dialog closed")
            d.destroy()

        dialog.connect("response", on_resp)
        dialog.show_all()

    dialog_btn = Gtk.Button(label="Dialog")
    dialog_btn.connect("clicked", on_dialog)
    btn_row.pack_start(dialog_btn, False, False, 0)

    def on_rebuild(_):
        if beta_holder[0] is not None:
            beta_box.remove(beta_holder[0])
            beta_holder[0].destroy()
            beta_holder[0] = None
        make_beta()
        note("rebuilt")

    rebuild_btn = Gtk.Button(label="Rebuild")
    rebuild_btn.connect("clicked", on_rebuild)
    btn_row.pack_start(rebuild_btn, False, False, 0)

    def on_vanish(_):
        if beta_holder[0] is not None:
            beta_box.remove(beta_holder[0])
            beta_holder[0].destroy()
            beta_holder[0] = None
        note("vanished")

    vanish_btn = Gtk.Button(label="Vanish")
    vanish_btn.connect("clicked", on_vanish)
    btn_row.pack_start(vanish_btn, False, False, 0)

    locked_btn = Gtk.Button(label="Locked")
    locked_btn.set_sensitive(False)
    btn_row.pack_start(locked_btn, False, False, 0)

    # Controls row: Wrap checkbox, Field entry, Colour combo
    ctrl_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
    vbox.pack_start(ctrl_row, False, False, 2)

    wrap_cb = Gtk.CheckButton(label="Wrap")
    wrap_cb.connect("toggled", lambda w: note(f"wrap {w.get_active()}"))
    ctrl_row.pack_start(wrap_cb, False, False, 0)

    field = named(Gtk.Entry(), "Field")
    field.set_text("start")
    field.set_width_chars(18)
    field.connect("changed", lambda e: note(f"field {e.get_text()}"))
    field.connect("key-press-event", lambda _w, ev: (note(f"key {Gdk.keyval_name(ev.keyval)}"), False)[1])
    ctrl_row.pack_start(field, False, False, 0)

    colour = Gtk.ComboBoxText()
    for name in ("Red", "Green", "Blue"):
        colour.append_text(name)
    colour.set_active(0)
    named(colour, "Colour")
    colour.connect("changed", lambda c: note(f"colour {c.get_active_text()}"))
    ctrl_row.pack_start(colour, False, False, 0)

    # Data row: scrollable Notes/Rows + Stock table (kept compact so Pad is >40% of window for OCR)
    data_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    vbox.pack_start(data_row, False, False, 2)

    rows_store = Gtk.ListStore(str)
    for idx in range(1, 31):
        rows_store.append([f"Row {idx}"])
    rows_view = named(Gtk.TreeView(model=rows_store), "Rows")
    rows_view.set_headers_visible(False)
    rows_view.append_column(Gtk.TreeViewColumn("Item", Gtk.CellRendererText(), text=0))
    rows_view.get_selection().connect(
        "changed",
        lambda sel: (
            lambda model, it: note(f"row {model[it][0]}") if it is not None else None
        )(*sel.get_selected()),
    )
    rows_scroll = Gtk.ScrolledWindow()
    rows_scroll.set_size_request(200, 72)
    rows_scroll.add(rows_view)
    rows_scroll.get_vadjustment().connect("value-changed", lambda adj: note(f"scrolled {int(adj.get_value())}"))
    data_row.pack_start(rows_scroll, False, False, 0)

    stock_store = Gtk.ListStore(str, int)
    for fruit, count in (("Apples", 12), ("Pears", 7), ("Plums", 30)):
        stock_store.append([fruit, count])
    stock_view = named(Gtk.TreeView(model=stock_store), "Stock")
    for col_idx, col_title in enumerate(("Fruit", "Count")):
        stock_view.append_column(Gtk.TreeViewColumn(col_title, Gtk.CellRendererText(), text=col_idx))
    stock_view.set_size_request(240, 72)
    data_row.pack_start(stock_view, False, False, 0)

    # Canvas Pad: bright yellow RGB(250, 240, 0), >40% of window area so blind_spot OCR inspects it.
    pad = named(Gtk.DrawingArea(), "Pad")
    pad.set_size_request(args.width - 16, 260)
    pad.add_events(
        Gdk.EventMask.BUTTON_PRESS_MASK
        | Gdk.EventMask.BUTTON_RELEASE_MASK
        | Gdk.EventMask.POINTER_MOTION_MASK
    )
    strokes = []
    active_stroke = [None]
    moves = [0]

    popup = Gtk.Menu()
    popped_item = Gtk.MenuItem(label="Popped")
    popped_item.connect("activate", lambda _: note("popped"))
    popup.append(popped_item)
    popup.show_all()

    def draw_pad(_widget, cr):
        cr.set_source_rgb(250 / 255.0, 240 / 255.0, 0.0)
        cr.paint()
        if args.ocr_banner:
            cr.set_source_rgb(0.0, 0.0, 0.0)
            layout = PangoCairo.create_layout(cr)
            layout.set_font_description(Pango.FontDescription("Sans Bold 26"))
            layout.set_text(args.ocr_banner, -1)
            cr.move_to(24, 18)
            PangoCairo.show_layout(cr, layout)
        cr.set_source_rgb(16 / 255.0, 32 / 255.0, 144 / 255.0)
        cr.set_line_width(4.0)
        for pts in strokes:
            if len(pts) >= 2:
                cr.move_to(pts[0][0], pts[0][1])
                for px, py in pts[1:]:
                    cr.line_to(px, py)
                cr.stroke()
            elif len(pts) == 1:
                cr.arc(pts[0][0], pts[0][1], 2.5, 0.0, 6.283185)
                cr.fill()
        return False

    def pad_press(_widget, event):
        if event.type == Gdk.EventType.DOUBLE_BUTTON_PRESS:
            note(f"double {int(event.x)},{int(event.y)}")
            return True
        if event.type != Gdk.EventType.BUTTON_PRESS:
            return False
        moves[0] = 0
        pts = [(event.x, event.y)]
        strokes.append(pts)
        active_stroke[0] = pts
        note(f"down {button_name(event.button)} {int(event.x)},{int(event.y)} mods={mods_text(event.state)}")
        pad.queue_draw()
        return True

    def pad_motion(_widget, event):
        btn_mask = (
            Gdk.ModifierType.BUTTON1_MASK
            | Gdk.ModifierType.BUTTON2_MASK
            | Gdk.ModifierType.BUTTON3_MASK
        )
        if (event.state & btn_mask) and active_stroke[0] is not None:
            moves[0] += 1
            active_stroke[0].append((event.x, event.y))
            # A pen (a tablet attached to the agents' pointer) reports pressure; a mouse does not.
            has_pressure, pressure = event.get_axis(Gdk.AxisUse.PRESSURE)
            if has_pressure:
                note(f"pressure {pressure:.2f}")
            pad.queue_draw()
        return True

    def pad_release(_widget, event):
        note(f"up {button_name(event.button)} {int(event.x)},{int(event.y)} moves={moves[0]}")
        active_stroke[0] = None
        pad.queue_draw()
        if event.button == 3:
            popup.popup(None, None, None, None, 0, Gtk.get_current_event_time())
        return True

    pad.connect("draw", draw_pad)
    pad.connect("button-press-event", pad_press)
    pad.connect("motion-notify-event", pad_motion)
    pad.connect("button-release-event", pad_release)
    vbox.pack_start(pad, True, True, 2)

    win.connect("destroy", Gtk.main_quit)
    win.show_all()
    GLib.idle_add(lambda: (note("ready"), False)[1])
    Gtk.main()


if __name__ == "__main__":
    sys.exit(main())
