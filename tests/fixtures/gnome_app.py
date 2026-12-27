# A window with an entry and a button that reports what reaches it, for gnome_app.rs.
import sys

import gi

version, name = sys.argv[1], sys.argv[2]
gi.require_version("Gtk", version)
gi.require_version("Gdk", version)
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

GTK3 = version == "3.0"


def report(*words):
    print(*words, flush=True)


def clipboard():
    if GTK3:
        return Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
    return Gdk.Display.get_default().get_clipboard()


def read_clipboard():
    if GTK3:
        report("CLIPBOARD", clipboard().wait_for_text())
    else:
        clipboard().read_text_async(
            None, lambda source, result: report("CLIPBOARD", source.read_text_finish(result)))


def ready(window):
    if not window.is_active():
        return GLib.SOURCE_CONTINUE
    if GTK3:
        clipboard().set_text("previous", -1)
    else:
        clipboard().set("previous")
    report("READY")
    return GLib.SOURCE_REMOVE


def activate(app):
    window = Gtk.ApplicationWindow(
        application=app, title=name, default_width=500, default_height=300)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10,
                  margin_top=20, margin_start=20)
    entry = Gtk.Entry()
    entry.connect("changed", lambda e: report("TEXT", e.get_text()))
    entry.connect("activate", lambda _: report("ENTER"))
    button = Gtk.Button(label="Push", halign=Gtk.Align.START)
    button.connect("clicked", lambda _: (report("CLICKED"), read_clipboard()))
    if GTK3:
        box.add(entry)
        box.add(button)
        window.add(box)
        window.add_events(Gdk.EventMask.SCROLL_MASK | Gdk.EventMask.SMOOTH_SCROLL_MASK)
        window.connect("scroll-event", lambda *_: report("SCROLL"))
        window.show_all()
    else:
        box.append(entry)
        box.append(button)
        window.set_child(box)
        scroll = Gtk.EventControllerScroll(flags=Gtk.EventControllerScrollFlags.VERTICAL)
        scroll.connect("scroll", lambda *_: report("SCROLL"))
        window.add_controller(scroll)
    window.present()
    entry.grab_focus()
    GLib.timeout_add(100, ready, window)


app = Gtk.Application(application_id=f"com.manaseslovera.DiloTest.{name}")
app.connect("activate", activate)
app.run([])
