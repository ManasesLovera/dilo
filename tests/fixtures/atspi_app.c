#include <gtk/gtk.h>
#include <string.h>

static gboolean add_button(gpointer data) {
    GtkWidget *row = GTK_WIDGET(data);
    GtkWidget *beta = gtk_button_new_with_label("Beta");
    gtk_box_pack_start(GTK_BOX(row), beta, TRUE, TRUE, 0);
    gtk_widget_show(beta);
    return G_SOURCE_REMOVE;
}

static gboolean update_text(gpointer data) {
    static unsigned int counter;
    char text[32];
    counter++;
    g_snprintf(text, sizeof(text), "update-%u", counter);
    gtk_entry_set_text(GTK_ENTRY(data), text);
    return G_SOURCE_CONTINUE;
}

int main(int argc, char **argv) {
    gtk_init(&argc, &argv);
    gboolean dynamic = argc > 1 && strcmp(argv[1], "--dynamic") == 0;
    gboolean noisy = argc > 1 && strcmp(argv[1], "--noisy") == 0;
    gboolean menus = argc > 1 && strcmp(argv[1], "--menus") == 0;

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Dilo AT-SPI integration");
    gtk_window_set_default_size(GTK_WINDOW(window), 420, 180);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);

    GtkWidget *column = gtk_box_new(GTK_ORIENTATION_VERTICAL, 12);
    gtk_container_set_border_width(GTK_CONTAINER(column), 24);
    gtk_container_add(GTK_CONTAINER(window), column);

    if (menus) {
        GtkWidget *bar = gtk_menu_bar_new();
        const char *names[] = {"File", "Edit"};
        for (guint i = 0; i < 2; i++) {
            GtkWidget *item = gtk_menu_item_new_with_label(names[i]);
            gtk_menu_item_set_submenu(GTK_MENU_ITEM(item), gtk_menu_new());
            gtk_menu_shell_append(GTK_MENU_SHELL(bar), item);
        }
        gtk_box_pack_start(GTK_BOX(column), bar, FALSE, FALSE, 0);
    }

    if (noisy) {
        GtkWidget *entry = gtk_entry_new();
        gtk_box_pack_start(GTK_BOX(column), entry, FALSE, FALSE, 0);
        g_timeout_add(10, update_text, entry);
    }

    GtkWidget *row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
    gtk_box_pack_start(GTK_BOX(column), row, TRUE, TRUE, 0);
    GtkWidget *alpha = gtk_button_new_with_label("Alpha");
    gtk_box_pack_start(GTK_BOX(row), alpha, TRUE, TRUE, 0);
    if (!dynamic && !menus) {
        GtkWidget *beta = gtk_button_new_with_label("Beta");
        gtk_box_pack_start(GTK_BOX(row), beta, TRUE, TRUE, 0);
    }
    if (dynamic) {
        g_timeout_add(400, add_button, row);
    }

    gtk_widget_show_all(window);
    gtk_main();
    return 0;
}
