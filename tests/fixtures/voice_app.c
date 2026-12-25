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

static gboolean on_scroll(GtkWidget *widget, GdkEventScroll *event, gpointer data) {
    (void)widget;
    (void)data;
    if (event->direction == GDK_SCROLL_UP) {
        log_line("scroll up");
    } else if (event->direction == GDK_SCROLL_DOWN) {
        log_line("scroll down");
    }
    return FALSE;
}

static gboolean on_grid_button_press(GtkWidget *widget, GdkEventButton *event, gpointer data) {
    (void)widget;
    (void)data;
    log_line("click %.0f %.0f root %.0f %.0f", event->x, event->y, event->x_root, event->y_root);
    return FALSE;
}

static gboolean on_map_event(GtkWidget *widget, GdkEvent *event, gpointer data) {
    (void)event;
    (void)data;
    gtk_widget_grab_focus(widget);
    return FALSE;
}

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);
    gboolean grid = argc > 1 && strcmp(argv[1], "--grid") == 0;
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo voice test");
    gtk_window_set_wmclass(GTK_WINDOW(window), "dilo-voice-app", "DiloVoiceApp");
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);
    gtk_widget_add_events(window, GDK_SCROLL_MASK | GDK_BUTTON_PRESS_MASK);
    g_signal_connect(window, "scroll-event", G_CALLBACK(on_scroll), NULL);

    if (grid) {
        gtk_window_set_default_size(GTK_WINDOW(window), 800, 600);
        GtkWidget *area = gtk_drawing_area_new();
        gtk_widget_set_size_request(area, 800, 600);
        gtk_widget_add_events(area, GDK_BUTTON_PRESS_MASK | GDK_SCROLL_MASK);
        g_signal_connect(area, "button-press-event", G_CALLBACK(on_grid_button_press), NULL);
        gtk_container_add(GTK_CONTAINER(window), area);
    } else {
        gtk_window_set_default_size(GTK_WINDOW(window), 420, 180);
        GtkWidget *row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
        gtk_container_set_border_width(GTK_CONTAINER(row), 24);
        gtk_container_add(GTK_CONTAINER(window), row);
        const char *names[] = {"Alpha", "Beta"};
        for (int i = 0; i < 2; i++) {
            GtkWidget *button = gtk_button_new_with_label(names[i]);
            gtk_box_pack_start(GTK_BOX(row), button, TRUE, TRUE, 0);
            g_signal_connect(button, "clicked", G_CALLBACK(on_button_clicked), (gpointer)names[i]);
            gtk_widget_add_events(button, GDK_SCROLL_MASK);
        }
    }
    g_signal_connect_after(window, "map-event", G_CALLBACK(on_map_event), NULL);
    gtk_widget_show_all(window);
    gtk_main();
    return 0;
}
