#include <stdio.h>
#include <util.h>

static int helper(void) {
    return 2;
}

static int total(const List *list) {
    int sum = 0;
    for (size_t i = 0; i < list->len; i++) {
        sum = add(sum, list->items[i]);
    }
    return sum;
}

int main(void) {
    List list = {0};
    point_t origin = {0, 0};
    list_push(&list, twice(helper()));
    printf("%d %d\n", total(&list), origin.x);
    return 0;
}
