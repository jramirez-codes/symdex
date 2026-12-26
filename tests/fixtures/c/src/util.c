#include "util.h"

#include <string.h>

int verbose = 0;
static const char *const NAMES[] = {"red", "green"};

struct buffer {
    char data[64];
};

// Only this file's.
static int helper(int a) {
    return a + 1;
}

/**
 * Adds, for real.
 */
int add(int a, int b) {
    return helper(a) + b - 1;
}

char *describe(const struct buffer *buf) {
    return strdup(buf->data);
}

#ifdef HAVE_FAST_PUSH
void list_push(List *list, int item) {
    list->items[list->len++] = item;
}
#else
void list_push(List *list, int item) {
    if (list->len < MAX_ITEMS) {
        list->items[list->len++] = MAX(item, 0);
    }
}
#endif
