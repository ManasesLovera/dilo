#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#include <gtk/gtk.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int target_x, target_y;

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
    fflush(file);
    fclose(file);
}

static gboolean on_draw(GtkWidget *widget, cairo_t *cr, gpointer data) {
    (void)widget;
    (void)data;
    cairo_set_source_rgb(cr, 240.0 / 255.0, 242.0 / 255.0, 245.0 / 255.0);
    cairo_paint(cr);
    return FALSE;
}

static gboolean on_press(GtkWidget *widget, GdkEventButton *event, gpointer data) {
    (void)widget;
    (void)data;
    log_line("press %.0f %.0f", event->x_root, event->y_root);
    return FALSE;
}

static gboolean on_scroll(GtkWidget *widget, GdkEventScroll *event, gpointer data) {
    (void)widget;
    (void)data;
    const char *direction = event->direction == GDK_SCROLL_UP     ? "up"
                            : event->direction == GDK_SCROLL_DOWN ? "down"
                                                                  : "other";
    log_line("scroll %s %.0f %.0f", direction, event->x_root, event->y_root);
    return FALSE;
}

static gboolean on_button_clicked(GtkButton *button, gpointer data) {
    (void)button;
    (void)data;
    log_line("button clicked");
    return FALSE;
}

static gboolean move_again(gpointer data) {
    GtkWidget *window = GTK_WIDGET(data);
    gtk_window_move(GTK_WINDOW(window), target_x, target_y);
    return G_SOURCE_REMOVE;
}

static gboolean on_map(GtkWidget *widget, GdkEvent *event, gpointer data) {
    (void)event;
    (void)data;
    gtk_window_move(GTK_WINDOW(widget), target_x, target_y);
    g_timeout_add(120, move_again, widget);
    log_line("ready %d %d", target_x, target_y);
    return FALSE;
}

int main(int argc, char **argv) {
    int width = 1280;
    int height = 800;
    int button = 0;
    int focusable = 1;
    target_x = 0;
    target_y = 0;
    for (int i = 1; i + 1 < argc; i += 2) {
        if (strcmp(argv[i], "--x") == 0) {
            target_x = atoi(argv[i + 1]);
        } else if (strcmp(argv[i], "--y") == 0) {
            target_y = atoi(argv[i + 1]);
        } else if (strcmp(argv[i], "--w") == 0) {
            width = atoi(argv[i + 1]);
        } else if (strcmp(argv[i], "--h") == 0) {
            height = atoi(argv[i + 1]);
        }
    }
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--button") == 0) {
            button = 1;
        } else if (strcmp(argv[i], "--no-focus") == 0) {
            focusable = 0;
        }
    }
    gtk_init(&argc, &argv);
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo floating logo target");
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
    gtk_window_set_resizable(GTK_WINDOW(window), FALSE);
    gtk_window_set_default_size(GTK_WINDOW(window), width, height);
    if (!focusable) {
        gtk_window_set_accept_focus(GTK_WINDOW(window), FALSE);
    }
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);
    g_signal_connect(window, "map-event", G_CALLBACK(on_map), NULL);
    if (button) {
        GtkWidget *widget = gtk_button_new_with_label("Target");
        g_signal_connect(widget, "clicked", G_CALLBACK(on_button_clicked), NULL);
        gtk_container_add(GTK_CONTAINER(window), widget);
        gtk_widget_set_can_focus(widget, TRUE);
        gtk_widget_grab_focus(widget);
    } else {
        GtkWidget *area = gtk_drawing_area_new();
        gtk_widget_add_events(area, GDK_BUTTON_PRESS_MASK | GDK_SCROLL_MASK);
        g_signal_connect(area, "draw", G_CALLBACK(on_draw), NULL);
        g_signal_connect(area, "button-press-event", G_CALLBACK(on_press), NULL);
        g_signal_connect(area, "scroll-event", G_CALLBACK(on_scroll), NULL);
        gtk_container_add(GTK_CONTAINER(window), area);
        gtk_widget_set_can_focus(area, TRUE);
    }
    gtk_widget_show_all(window);
    gtk_window_move(GTK_WINDOW(window), target_x, target_y);
    gtk_main();
    return 0;
}
