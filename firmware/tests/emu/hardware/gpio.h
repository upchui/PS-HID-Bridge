// Stand-in for the pico-sdk's GPIO in the emulation: no measuring pins.
#ifndef EMU_HARDWARE_GPIO_H
#define EMU_HARDWARE_GPIO_H

#include <stdint.h>

static inline void gpio_xor_mask(uint32_t mask) {
    (void)mask;
}

#endif
