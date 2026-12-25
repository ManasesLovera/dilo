#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#include <gtk/gtk.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static GtkWidget *text_view;
static gboolean buffer_dirty = FALSE;

static void log_line(const char *fmt, ...) {
    const char *path = getenv("DILO_TEST_LOG");
    if (!path || !*path) {
        return;
    }
    FILE *file = fopen(path, "a");
    if (!file) {
        return;
    }
    va_list args;
    va_start(args, fmt);
    vfprintf(file, fmt, args);
    va_end(args);
    fputc('\n', file);
    fclose(file);
}

static void log_buffer(void) {
    if (!text_view || !buffer_dirty) {
        return;
    }
    buffer_dirty = FALSE;
    GtkTextBuffer *buffer = gtk_text_view_get_buffer(GTK_TEXT_VIEW(text_view));
    GtkTextIter start, end;
    gtk_text_buffer_get_bounds(buffer, &start, &end);
    gchar *text = gtk_text_buffer_get_text(buffer, &start, &end, FALSE);
    if (!text) {
        return;
    }
    const char *path = getenv("DILO_TEST_LOG");
    if (path && *path) {
        FILE *file = fopen(path, "a");
        if (file) {
            glong chars = g_utf8_strlen(text, -1);
            fprintf(file, "buffer %ld ", (long)chars);
            for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
                fprintf(file, "%02x", *p);
            }
            fputc('\n', file);
            fclose(file);
        }
    }
    g_free(text);
}

static gboolean flush_buffer(gpointer data) {
    (void)data;
    log_buffer();
    return G_SOURCE_CONTINUE;
}

static void on_buffer_changed(GtkTextBuffer *buffer, gpointer data) {
    (void)buffer;
    (void)data;
    buffer_dirty = TRUE;
}

static gboolean is_special(guint keyval) {
    switch (keyval) {
    case GDK_KEY_Return:
    case GDK_KEY_KP_Enter:
    case GDK_KEY_Tab:
    case GDK_KEY_ISO_Left_Tab:
    case GDK_KEY_Escape:
    case GDK_KEY_BackSpace:
    case GDK_KEY_Delete:
    case GDK_KEY_Up:
    case GDK_KEY_Down:
    case GDK_KEY_Left:
    case GDK_KEY_Right:
    case GDK_KEY_Home:
    case GDK_KEY_End:
    case GDK_KEY_Page_Up:
    case GDK_KEY_Page_Down:
        return TRUE;
    default:
        return FALSE;
    }
}

static gboolean on_text_key_press(GtkWidget *widget, GdkEventKey *event, gpointer data) {
    (void)widget;
    (void)data;
    GdkModifierType mods = event->state & (GDK_CONTROL_MASK | GDK_MOD1_MASK | GDK_MOD4_MASK);
    if (mods != 0 || is_special(event->keyval)) {
        const char *name = gdk_keyval_name(event->keyval);
        if (!name) {
            name = "unknown";
        }
        log_line("key %s %u", name, (unsigned)event->state);
    }
    return FALSE;
}

static gboolean on_map_event(GtkWidget *widget, GdkEvent *event, gpointer data) {
    (void)event;
    (void)data;
    const char *class_name = (const char *)g_object_get_data(G_OBJECT(widget), "dilo-class");
    gtk_widget_grab_focus(text_view);
    log_line("ready %s", class_name ? class_name : "");
    return FALSE;
}

int main(int argc, char **argv) {
    const char *class_name = "DiloText";
    for (int i = 1; i + 1 < argc; i++) {
        if (strcmp(argv[i], "--class") == 0) {
            class_name = argv[i + 1];
        }
    }
    gtk_init(&argc, &argv);

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo text test");
    gtk_window_set_default_size(GTK_WINDOW(window), 600, 300);
    gchar *lower = g_ascii_strdown(class_name, -1);
    gtk_window_set_wmclass(GTK_WINDOW(window), lower, class_name);
    g_free(lower);
    g_object_set_data(G_OBJECT(window), "dilo-class", (gpointer)class_name);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);

    text_view = gtk_text_view_new();
    gtk_text_view_set_wrap_mode(GTK_TEXT_VIEW(text_view), GTK_WRAP_WORD_CHAR);
    gtk_widget_add_events(text_view, GDK_KEY_PRESS_MASK);
    g_signal_connect(text_view, "key-press-event", G_CALLBACK(on_text_key_press), NULL);
    g_signal_connect(gtk_text_view_get_buffer(GTK_TEXT_VIEW(text_view)), "changed",
                     G_CALLBACK(on_buffer_changed), NULL);

    GtkWidget *scroll = gtk_scrolled_window_new(NULL, NULL);
    gtk_container_add(GTK_CONTAINER(scroll), text_view);
    gtk_container_add(GTK_CONTAINER(window), scroll);
    g_signal_connect_after(window, "map-event", G_CALLBACK(on_map_event), NULL);

    gtk_widget_show_all(window);
    gtk_widget_grab_focus(text_view);
    g_timeout_add(15, flush_buffer, NULL);
    gtk_main();
    log_buffer();
    return 0;
}
