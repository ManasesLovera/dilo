#include <gtk/gtk.h>

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo AT-SPI integration");
    gtk_window_set_default_size(GTK_WINDOW(window), 420, 180);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);

    GtkWidget *row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
    gtk_container_set_border_width(GTK_CONTAINER(row), 24);
    GtkWidget *alpha = gtk_button_new_with_label("Alpha");
    GtkWidget *beta = gtk_button_new_with_label("Beta");
    gtk_box_pack_start(GTK_BOX(row), alpha, TRUE, TRUE, 0);
    gtk_box_pack_start(GTK_BOX(row), beta, TRUE, TRUE, 0);
    gtk_container_add(GTK_CONTAINER(window), row);

    gtk_widget_show_all(window);
    gtk_main();
    return 0;
}
