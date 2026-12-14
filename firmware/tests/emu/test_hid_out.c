// Emulation of the board's USB side: the real hid_out.c (with usb_timing.c
// and input_state.c) against a fake USB device controller and a host that
// polls the mouse endpoint once per millisecond, like the PlayStation. A
// main loop as in main.c receives datagrams, which arrive once per
// millisecond at a chosen point before the host's poll, with jitter, now
// and then a late one (system or network) and pauses in the motion.
//
// Every input carries one count of motion (dx = 1), so the report the host
// fetches tells which inputs it carried; their wait (arrival -> fetched) is
// measured here, independently of the board's own statistics.
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "mini_test.h"

#include "diag.h"
#include "hid_out.h"
#include "input_state.h"
#include "latency.h"
#include "tusb.h"
#include "usb_descriptors.h"
#include "usb_timing.h"

#define FRAME_US 1000
#define LOOP_US 6        // one pass of the main loop when it has nothing to do
#define RX_MIN_US 40     // receiving and applying a datagram ...
#define RX_SPREAD_US 8   // ... takes up to this much longer
#define TOKEN_MARGIN_US 3  // a report must be in the controller this long before the host's IN token
#define COMPLETE_US 13   // IN token -> "transfer complete" (data and handshake on the bus)

uint64_t g_emu_now;
pshb_diag_t g_diag;

static input_state_t s_input;
static uint32_t s_rand = 12345;

static uint32_t rnd(uint32_t n) {
    s_rand = s_rand * 1103515245u + 12345u;
    return (s_rand >> 8) % n;
}

// ---------------------------------------------------------------- USB device controller

static struct {
    bool armed;
    uint64_t armed_at;
    uint8_t report[8];
    uint16_t len;
} s_ep[ITF_COUNT];

bool tud_suspended(void) {
    return false;
}

bool tud_hid_n_ready(uint8_t instance) {
    return !s_ep[instance].armed;
}

bool tud_hid_n_report(uint8_t instance, uint8_t report_id, void const *report, uint16_t len) {
    (void)report_id;
    if (s_ep[instance].armed || len > sizeof(s_ep[instance].report)) return false;
    s_ep[instance].armed = true;
    s_ep[instance].armed_at = g_emu_now;
    memcpy(s_ep[instance].report, report, len);
    s_ep[instance].len = len;
    return true;
}

// ---------------------------------------------------------------- the host

static uint64_t s_next_token;      // the host's next IN token to the mouse endpoint
static uint64_t s_complete_at;     // "transfer complete" waiting for the main loop (0 = none)
static uint8_t s_fetched[8];
static uint16_t s_fetched_len;

// Arrival times of the inputs applied but not fetched yet, oldest first.
static uint64_t s_fifo[256];
static unsigned s_head, s_tail;
// Measured waits (arrival -> fetched by the host).
static uint64_t s_wait_sum, s_wait_n;
static bool s_measure;

// The report goes out; the endpoint stays busy until the main loop has
// handled "transfer complete" (as in TinyUSB: tud_task() frees it, then
// calls tud_hid_report_complete_cb).
static void in_token(uint64_t t) {
    if (!s_ep[ITF_MOUSE].armed || s_complete_at || s_ep[ITF_MOUSE].armed_at + TOKEN_MARGIN_US > t) return;  // NAK
    memcpy(s_fetched, s_ep[ITF_MOUSE].report, s_ep[ITF_MOUSE].len);
    s_fetched_len = s_ep[ITF_MOUSE].len;
    s_complete_at = t + COMPLETE_US;
    int16_t dx = (int16_t)(s_fetched[1] | (s_fetched[2] << 8));
    for (int i = 0; i < dx && s_head != s_tail; i++) {
        uint64_t arrival = s_fifo[s_head++ % 256];
        if (s_measure) {
            s_wait_sum += t - arrival;
            s_wait_n++;
        }
    }
}

// Let time pass; the host polls meanwhile, whatever the CPU does.
static void advance(uint64_t to) {
    while (s_next_token <= to) {
        g_emu_now = s_next_token;
        in_token(s_next_token);
        s_next_token += FRAME_US;
    }
    g_emu_now = to;
}

// ---------------------------------------------------------------- the network

static uint64_t s_next_arrival;  // the next datagram reaches the network chip (INTn)
static uint32_t s_before_us;     // it arrives this long before the host's IN token ...
static uint64_t s_arrival_frame; // ... of this frame

static void plan_arrival(void) {
    for (;;) {
        s_arrival_frame += FRAME_US;
        if (rnd(1000) < 5) continue;  // a pause in the motion
        uint64_t t = s_arrival_frame - s_before_us + rnd(31) - 15;
        if (rnd(100) < 2) t += 50 + rnd(350);  // late (the PC or the network was busy)
        s_next_arrival = t;
        return;
    }
}

// ---------------------------------------------------------------- the main loop (main.c)

static void loop_once(void) {
    // tud_task(): the "transfer complete" event.
    if (s_complete_at && s_complete_at <= g_emu_now) {
        s_complete_at = 0;
        s_ep[ITF_MOUSE].armed = false;
        tud_hid_report_complete_cb(ITF_MOUSE, s_fetched, s_fetched_len);
    }
    // net_service(): one datagram.
    if (s_next_arrival <= g_emu_now) {
        uint64_t edge = s_next_arrival;
        plan_arrival();
        hid_out_before_rx();
        advance(g_emu_now + RX_MIN_US + rnd(RX_SPREAD_US + 1));
        input_state_add_motion(&s_input, 1, 0, 0, 0);
        s_fifo[s_tail++ % 256] = edge;
        hid_out_note_input(edge);
        hid_out_after_rx();
    }
    hid_out_service();
    advance(g_emu_now + LOOP_US);
}

static void run_for(uint64_t us) {
    uint64_t end = g_emu_now + us;
    while (g_emu_now < end) loop_once();
}

// ---------------------------------------------------------------- scenarios

typedef struct {
    double wait_avg;      // measured here: arrival -> fetched (IN token)
    double board_usb_avg; // the board's own "packet -> fetched" (to the completion event)
    uint32_t misses, skips, cutoff;
} result_t;

// A mean from a histogram (bucket middles; the last bucket at its maximum).
static double hist_mean(const latency_hist_t *h) {
    double sum = 0;
    uint64_t n = 0;
    for (uint32_t i = 0; i < PSHB_LAT_BUCKETS; i++) {
        double v = i == PSHB_LAT_BUCKETS - 1 ? h->max_us : (i + 0.5) * h->bucket_us;
        sum += v * h->buckets[i];
        n += h->buckets[i];
    }
    return n ? sum / (double)n : 0;
}

// Inputs arrive `before_us` before the host's poll (once per frame).
static result_t scenario(uint32_t before_us) {
    tud_umount_cb();
    hid_out_service();  // not mounted: forgets what was waiting
    memset(s_ep, 0, sizeof(s_ep));
    input_state_init(&s_input);
    s_head = s_tail = 0;
    s_complete_at = 0;
    s_next_token = (g_emu_now / FRAME_US + 2) * FRAME_US;
    s_before_us = before_us;
    s_arrival_frame = s_next_token;
    plan_arrival();
    tud_mount_cb();

    s_measure = false;
    run_for(1500000);  // the board learns the host's phase and its own speed
    memset(&g_diag, 0, sizeof(g_diag));
    latency_init(&g_diag.usb, 50);
    latency_init(&g_diag.gap, 20);
    latency_init(&g_diag.armed, 20);
    s_wait_sum = s_wait_n = 0;
    s_measure = true;
    run_for(1000000);

    result_t r = {
        .wait_avg = s_wait_n ? (double)s_wait_sum / (double)s_wait_n : 0,
        .board_usb_avg = hist_mean(&g_diag.usb),
        .misses = g_diag.mouse_misses,
        .skips = g_diag.mouse_host_skips,
    };
    run_for(1000000);  // the cutoff is published once per second
    r.cutoff = g_diag.mouse_cutoff_us;
    printf("  input %4u us before the poll: waits %6.0f us (board: %6.0f), missed %u, skipped %u\n", before_us,
           r.wait_avg, r.board_usb_avg, r.misses, r.skips);
    return r;
}

TEST(early_input_makes_the_poll) {
    result_t r = scenario(300);
    CHECK(r.wait_avg > 290 && r.wait_avg < 330);
    CHECK_EQ_U(r.misses, 0);
}

// The board could take this input along: reading and decrypting it ends
// well before the poll. It used to arm the waiting report before every
// datagram that came within 100 µs plus the lead, so after one late input
// every input after it went a frame late (about 1.1 ms instead of 0.1 ms).
TEST(input_shortly_before_the_poll_makes_it) {
    for (uint32_t before = 100; before <= 140; before += 20) {
        result_t r = scenario(before);
        CHECK(r.wait_avg < before + 60);
        CHECK_EQ_U(r.misses, 0);
    }
}

// Too late to read and decrypt it before the poll: the next one.
TEST(input_right_before_the_poll_takes_the_next) {
    result_t r = scenario(20);
    CHECK(r.wait_avg > 1000 && r.wait_avg < 1060);
    CHECK_EQ_U(r.misses, 0);
}

// Over every point within the frame the wait evens out to half a frame
// plus the cutoff, which the app shows as "on average" (pshb_core
// update::fetch_average_us: 500 + detect + mouse_cutoff_us + skipped).
TEST(average_over_the_frame_is_what_the_app_shows) {
    double board_sum = 0, wait_sum = 0;
    uint32_t cutoff = 0, phases = 0;
    for (uint32_t before = 0; before < FRAME_US; before += 50) {
        result_t r = scenario(before);
        board_sum += r.board_usb_avg;
        wait_sum += r.wait_avg;
        cutoff = r.cutoff;
        phases++;
        CHECK_EQ_U(r.misses, 0);
    }
    double board = board_sum / phases, wait = wait_sum / phases;
    double shown = FRAME_US / 2.0 + LOOP_US / 2.0 + cutoff;
    printf("  average over the frame: waits %.0f us, board measures %.0f us, the app shows %.0f us (cutoff %u us)\n",
           wait, board, shown, cutoff);
    // The cutoff: the longest datagram plus the margin after it.
    CHECK(cutoff >= RX_MIN_US + RX_SPREAD_US + USB_TIMING_LEAD_MIN_US);
    CHECK(cutoff <= RX_MIN_US + RX_SPREAD_US + USB_TIMING_LEAD_MIN_US + 5);
    CHECK(board > shown - 40 && board < shown + 40);
    CHECK(wait < 600);
}

int main(void) {
    input_state_init(&s_input);
    hid_out_init(&s_input);
    latency_init(&g_diag.usb, 50);
    latency_init(&g_diag.gap, 20);
    latency_init(&g_diag.armed, 20);
    RUN(early_input_makes_the_poll);
    RUN(input_shortly_before_the_poll_makes_it);
    RUN(input_right_before_the_poll_takes_the_next);
    RUN(average_over_the_frame_is_what_the_app_shows);
    return TEST_SUMMARY();
}
