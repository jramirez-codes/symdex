/* Before the error. */
int before(int a) {
    return a;
}

int broken(int a) {
    return before(a) +;
}

EXPORTED int after(void) {
    return before(1);
}

int unclosed(int a {
