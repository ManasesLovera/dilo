#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#include <gtk/gtk.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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

static void on_button_clicked(GtkButton *button, gpointer data) {
    (void)button;
    log_line("button %s", (const char *)data);
}

static gboolean on_window_button_press(GtkWidget *widget, GdkEventButton *event, gpointer data) {
    (void)widget;
    (void)data;
    log_line("click %.0f %.0f root %.0f %.0f", event->x, event->y, event->x_root, event->y_root);
    return FALSE;
}

static gboolean on_window_key_press(GtkWidget *widget, GdkEventKey *event, gpointer data) {
    (void)widget;
    (void)data;
    const char *name = gdk_keyval_name(event->keyval);
    if (name) {
        log_line("key %s", name);
    }
    return FALSE;
}

static gboolean on_map_event(GtkWidget *widget, GdkEvent *event, gpointer data) {
    (void)event;
    (void)data;
    gtk_widget_grab_focus(widget);
    return FALSE;
}

static gboolean log_origin(gpointer data) {
    GtkWidget *widget = GTK_WIDGET(data);
    GdkWindow *gw = gtk_widget_get_window(widget);
    if (!gw) {
        return G_SOURCE_CONTINUE;
    }
    int ox = 0, oy = 0;
    gdk_window_get_origin(gw, &ox, &oy);
    int width = gdk_window_get_width(gw);
    int height = gdk_window_get_height(gw);
    log_line("origin %d %d %d %d", ox, oy, width, height);
    printf("READY\n");
    fflush(stdout);
    return G_SOURCE_REMOVE;
}

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);
    gboolean empty = argc > 1 && strcmp(argv[1], "--empty") == 0;
    gboolean terminal = argc > 1 && strcmp(argv[1], "--terminal") == 0;
    gboolean grid = empty || terminal;

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo typed test");
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);
    g_signal_connect(window, "key-press-event", G_CALLBACK(on_window_key_press), NULL);
    gtk_widget_add_events(window, GDK_KEY_PRESS_MASK);

    if (grid) {
        gtk_window_set_default_size(GTK_WINDOW(window), 800, 600);
        if (terminal) {
            gtk_window_set_wmclass(GTK_WINDOW(window), "ptyxis", "Ptyxis");
        } else {
            gtk_window_set_wmclass(GTK_WINDOW(window), "dilo-grid-app", "DiloGridApp");
        }
        GtkWidget *area = gtk_drawing_area_new();
        gtk_widget_set_size_request(area, 800, 600);
        gtk_widget_add_events(area, GDK_BUTTON_PRESS_MASK);
        g_signal_connect(area, "button-press-event", G_CALLBACK(on_window_button_press), NULL);
        gtk_container_add(GTK_CONTAINER(window), area);
    } else {
        gtk_window_set_default_size(GTK_WINDOW(window), 420, 180);
        gtk_window_set_wmclass(GTK_WINDOW(window), "dilo-click-app", "DiloClickApp");
        GtkWidget *row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
        gtk_container_set_border_width(GTK_CONTAINER(row), 24);
        gtk_container_add(GTK_CONTAINER(window), row);
        GtkWidget *alpha = gtk_button_new_with_label("Alpha");
        gtk_box_pack_start(GTK_BOX(row), alpha, TRUE, TRUE, 0);
        g_signal_connect(alpha, "clicked", G_CALLBACK(on_button_clicked), (gpointer) "Alpha");
        GtkWidget *beta = gtk_button_new_with_label("Beta");
        gtk_box_pack_start(GTK_BOX(row), beta, TRUE, TRUE, 0);
        g_signal_connect(beta, "clicked", G_CALLBACK(on_button_clicked), (gpointer) "Beta");
        g_signal_connect(alpha, "key-press-event", G_CALLBACK(on_window_key_press), NULL);
        g_signal_connect(beta, "key-press-event", G_CALLBACK(on_window_key_press), NULL);
    }

    g_signal_connect_after(window, "map-event", G_CALLBACK(on_map_event), NULL);
    gtk_widget_show_all(window);
    g_idle_add(log_origin, window);

    gtk_main();
    return 0;
}
