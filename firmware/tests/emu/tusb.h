// Stand-in for TinyUSB in the emulation (test_hid_out.c): the part of the
// device API hid_out.c uses; the emulation implements it as a USB device
// controller with one buffer per endpoint.
#ifndef EMU_TUSB_H
#define EMU_TUSB_H

#include <stdbool.h>
#include <stdint.h>

#define HID_PROTOCOL_BOOT 0

typedef enum {
    HID_REPORT_TYPE_INVALID = 0,
    HID_REPORT_TYPE_INPUT,
    HID_REPORT_TYPE_OUTPUT,
    HID_REPORT_TYPE_FEATURE,
} hid_report_type_t;

bool tud_suspended(void);
bool tud_hid_n_ready(uint8_t instance);
bool tud_hid_n_report(uint8_t instance, uint8_t report_id, void const *report, uint16_t len);

// Callbacks, implemented by hid_out.c.
void tud_mount_cb(void);
void tud_umount_cb(void);
void tud_resume_cb(void);
void tud_hid_report_complete_cb(uint8_t instance, uint8_t const *report, uint16_t len);
void tud_hid_set_protocol_cb(uint8_t instance, uint8_t protocol);
uint16_t tud_hid_get_report_cb(uint8_t instance, uint8_t report_id, hid_report_type_t report_type,
                               uint8_t *buffer, uint16_t reqlen);
void tud_hid_set_report_cb(uint8_t instance, uint8_t report_id, hid_report_type_t report_type,
                           uint8_t const *buffer, uint16_t bufsize);

#endif
