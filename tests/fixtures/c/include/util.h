/* Utilities shared by the programs. */
#ifndef UTIL_H
#define UTIL_H

#include <stddef.h>

/** The most items a list holds. */
#define MAX_ITEMS 16
// The larger of two values.
#define MAX(a, b) ((a) > (b) ? (a) : (b))

struct buffer;

/* A growable list. */
typedef struct {
    int items[MAX_ITEMS];
    size_t len;
} List, *ListPtr;

/// A point with a name.
typedef struct point {
    int x;
    int y;
} point_t;

typedef struct node node;
struct node {
    node *next;
};

typedef int (*compare_fn)(const void *, const void *);

enum color { RED, GREEN };

union number {
    int i;
    float f;
};

extern int verbose;

#ifdef __cplusplus
extern "C" {
#endif

/* Adds two numbers. */
int add(int a, int b);
char *describe(const struct buffer *buf);
void list_push(List *list, int item);

#ifdef __cplusplus
}
#endif

static inline int twice(int a) { return add(a, a); }

#endif
