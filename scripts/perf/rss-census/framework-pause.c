#include <unistd.h>

/* Deliberately does no work after dyld has resolved the linked image set. */
int main(void) {
    for (;;) pause();
}
