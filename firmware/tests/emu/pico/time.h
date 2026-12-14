// Stand-in for the pico-sdk's clock in the emulation (test_hid_out.c): the
// emulated time, in microseconds.
#ifndef EMU_PICO_TIME_H
#define EMU_PICO_TIME_H

#include <stdint.h>

typedef uint64_t absolute_time_t;

extern uint64_t g_emu_now;

static inline uint64_t time_us_64(void) {
    return g_emu_now;
}
static inline absolute_time_t get_absolute_time(void) {
    return g_emu_now;
}
static inline int64_t absolute_time_diff_us(absolute_time_t from, absolute_time_t to) {
    return (int64_t)(to - from);
}

#endif
