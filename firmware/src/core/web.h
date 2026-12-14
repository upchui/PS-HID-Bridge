// Board web interface: routes, sessions, settings changes.
// Portable: the platform provides a backend (status, flash, reboot, random)
// and moves bytes between sockets and web_conn_t.
//
// Security:
//  * login with Argon2id password, growing lockout after failed attempts
//    (counted per sender address, so guessing from one address does not
//    lock the owner out at another)
//  * session cookie (HttpOnly, SameSite=Strict), 30 min idle timeout
//  * every POST from the browser needs the header "X-PSHB: 1" (no
//    cross-site requests); requests signed with the key (protocol/SPEC.md)
//    are allowed without login
//  * the Host header must be an address or the board's own name (no DNS
//    rebinding: a web page cannot make itself the board's origin)
//  * until the factory password is changed, only /api/password (and the
//    signed requests) work
#ifndef PSHB_WEB_H
#define PSHB_WEB_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "http.h"
#include "monocypher.h"
#include "settings.h"

#define WEB_SESSIONS 2
#define WEB_CHALLENGES 4  // outstanding challenges for signed requests and uploads
#define WEB_LOCKOUTS 8    // sender addresses whose failed password attempts are counted
#define WEB_LOCKOUT_FORGET_US (15ull * 60 * 1000000)  // a failed attempt counts this long
#define WEB_HOSTNAME_MAX 24
#define WEB_SESSION_IDLE_US (30ull * 60 * 1000000)

typedef struct {
    uint32_t fw_version;
    uint64_t uptime_ms;
    uint8_t mac[6];
    uint8_t ip[4], mask[4], gw[4], dns[4];
    bool link_up;
    const char *net_state;  // "No link", "DHCP running", "Ready", ...
    uint8_t usb_status;     // PSHB_STATUS_* bits
    bool failsafe;
    uint32_t rx_ok, rx_auth_fail, rx_replay, rx_filtered, rx_malformed;
    const char *partition;  // active firmware slot ("A", "B" or "-")
    bool watchdog_reset;    // this start followed a restart by the watchdog (a core hung)
    // The name the board answers to by mDNS ("wohnzimmer-ps5.local");
    // NULL or "" while it is not answering (probing, no network).
    const char *local_name;

    // Input path diagnostics measured by core 0 since boot (count 0 = none).
    uint32_t lat_usb_count;                   // reports fetched by the host
    uint32_t lat_usb_p50_us, lat_usb_p95_us;  // packet arrival -> report fetched
    uint32_t lat_usb_max_us;
    uint32_t lat_rx_p50_us, lat_rx_max_us;  // packet noticed -> applied (SPI + decryption)
    uint32_t mouse_inputs;   // packets with mouse input
    uint32_t mouse_waits;    // ... of them arrived while a report was already armed
    uint32_t mouse_misses;   // reports armed too late for their fetch (one frame later)
    uint32_t mouse_lead_us;  // reports are armed this long before the fetch (0 = right away)
} web_status_t;

// One stage of the input path: count, minimum, median, 99th percentile and
// maximum in microseconds (percentiles are bucket upper edges).
typedef struct {
    uint32_t n, min, p50, p99, max;
} web_lat_t;

// Detailed latency diagnostics (GET /api/diag, see docs/latency.md).
typedef struct {
    web_lat_t ready;   // INTn -> input applied ("packet -> report ready")
    web_lat_t ready1;  // the same, first datagram of a receive round only
    web_lat_t detect;  // INTn -> noticed by the main loop
    web_lat_t bus;     // core 0 waits for the SPI bus (per receive round)
    web_lat_t spi;     // reading one datagram over SPI
    web_lat_t handle;  // checks + decryption + apply
    web_lat_t usb;     // INTn -> report fetched by the host
    web_lat_t gap;     // between two mouse reports fetched by the host
    web_lat_t armed;   // mouse report armed -> fetched
    uint32_t rounds, datagrams;  // receive rounds and datagrams read in them
    uint32_t core0_spi;          // SPI transactions by core 0
    uint32_t cr_busy;            // command register still busy at the next command
    uint32_t mouse_inputs, mouse_waits, mouse_fetches, mouse_misses, mouse_lead_us;
    uint32_t mouse_host_skips;   // armed in time, fetched a frame later (the host skipped)
    uint32_t mouse_floor_us;     // lowest lead right now
    uint32_t mouse_cutoff_us;    // a packet noticed less than this before a fetch takes the next (0 = not known)
    uint32_t crypto_min_ns, crypto_avg_ns, crypto_max_ns;  // decrypting one INPUT packet
    bool crypto_fast;            // optimised ChaCha20 for this CPU in use
    uint32_t crypto_helped;      // packets whose second ChaCha20 block the other core computed
    uint32_t crypto_alone;       // ... and the ones computed by one core alone
    uint32_t spi_hz;             // SPI clock to the W5500
    uint32_t bus_timeouts;       // receive rounds skipped: the SPI bus stayed taken
} web_diag_t;

// Clock speeds as they are (the settings say what is wanted).
typedef struct {
    uint32_t cpu_hz, spi_hz;
    bool cpu_fell_back;    // 200 MHz wanted, but it did not get through its trial
    bool spi_fast_failed;  // the fast SPI clock failed its self-test
} web_clock_t;

typedef struct {
    void *ctx;
    void (*status)(void *ctx, web_status_t *out);
    // Clock speeds in use (optional).
    void (*clock)(void *ctx, web_clock_t *out);
    // Latency diagnostics, and starting them over (both optional).
    void (*diag)(void *ctx, web_diag_t *out);
    void (*diag_reset)(void *ctx);
    bool (*save)(void *ctx, const pshb_settings_t *s);
    // New key / sender filter for the input path (takes effect immediately).
    void (*apply)(void *ctx, const pshb_settings_t *s);
    void (*reboot)(void *ctx);
    void (*factory_reset)(void *ctx);  // erase settings, then reboot
    void (*random)(void *ctx, uint8_t *buf, size_t n);
    uint64_t (*now_us)(void *ctx);

    // Firmware update: the UF2 file is streamed in; errors as readable text.
    bool (*ota_begin)(void *ctx, uint32_t size, char *err, size_t err_cap);
    bool (*ota_write)(void *ctx, const uint8_t *data, size_t len);
    bool (*ota_finish)(void *ctx, uint32_t crc, char *err, size_t err_cap);
    void (*ota_abort)(void *ctx);
    // Boot the new firmware (called after the response has been sent).
    void (*ota_activate)(void *ctx);
} web_backend_t;

// Failed password attempts from one sender address.
typedef struct {
    uint32_t ip;        // a.b.c.d as 0xaabbccdd
    uint32_t failed;    // 0 = free entry
    uint64_t last_us;   // the last failed attempt
    uint64_t until_us;  // locked out until
} web_lockout_t;

typedef struct {
    const web_backend_t *be;
    pshb_settings_t *settings;
    struct {
        char token[33];
        uint64_t last_us;
        bool used;
    } sessions[WEB_SESSIONS];
    web_lockout_t lockouts[WEB_LOCKOUTS];
    // Shared by every address that finds `lockouts` full (see web.c).
    web_lockout_t lockout_shared;
    // The connection streaming a firmware image (one update at a time).
    const void *ota_owner;
    // Challenges for requests and uploads signed with the key (see
    // protocol/SPEC.md): each good for one use until `until_us` (0 = free).
    // Several at once, so the app, pshb-cli and an update do not take each
    // other's; `ip` is who asked for it.
    struct {
        uint8_t nonce[16];
        uint64_t until_us;
        uint32_t ip;
    } challenges[WEB_CHALLENGES];
    // The board's own name ("ps-hid-bridge-xxxxxx"), allowed as Host.
    char hostname[WEB_HOSTNAME_MAX];
    // The running firmware upload: whether it is signed, the body hash its
    // (already checked) signature covers, and the hash of the body so far.
    bool ota_signed;
    uint8_t ota_signed_hash[32];
    crypto_blake2b_ctx ota_hash;
    // Measurement builds: POST /api/bench/sink takes uploads like a firmware
    // update and throws them away (network load without flash writes).
    bool bench_sink;
} web_app_t;

typedef enum { WEB_AFTER_NONE, WEB_AFTER_REBOOT, WEB_AFTER_FACTORY_RESET, WEB_AFTER_OTA } web_after_t;

typedef struct {
    http_req_t req;
    char head[512];
    size_t head_len;
    const uint8_t *body;
    size_t body_len;
    char dyn[1536];
    size_t sent;
    bool responding;
    web_after_t after;
    uint64_t started_us;
    bool ota;          // this request streams a firmware image
    bool ota_failed;
    bool sink;         // this request streams into the bench sink
    uint32_t sink_bytes;
    // Answered before the body arrived (an upload refused at once): its
    // rest is read and thrown away before closing, so the client, still
    // sending, gets the answer instead of a reset connection.
    uint32_t discard_left;
    // The client's address (a.b.c.d as 0xaabbccdd; 0 = unknown): set by the
    // platform after web_conn_reset.
    uint32_t peer_ip;
} web_conn_t;

void web_app_init(web_app_t *app, const web_backend_t *be, pshb_settings_t *settings);

// The board's own name, accepted in the Host header besides addresses.
void web_app_set_hostname(web_app_t *app, const char *name);

void web_conn_reset(web_conn_t *c, uint64_t now_us);

// Feed received bytes; once the request is complete a response is prepared.
void web_conn_input(web_app_t *app, web_conn_t *c, const uint8_t *data, size_t len);

// Next contiguous piece of the response (0 = nothing to send right now).
size_t web_conn_output(const web_conn_t *c, const uint8_t **data);

// `n` bytes were sent. When the response is complete, deferred actions
// (reboot, factory reset) run and web_conn_done() becomes true.
void web_conn_sent(web_app_t *app, web_conn_t *c, size_t n);

bool web_conn_done(const web_conn_t *c);

// The client has finished sending (half-closed): nothing more to read.
void web_conn_input_end(web_conn_t *c);

// The connection is being closed (done, timeout or client gone). Aborts an
// unfinished firmware upload.
void web_conn_close(web_app_t *app, web_conn_t *c);

// Parse "a.b.c.d"; false on anything else.
bool web_parse_ip(const char *s, uint8_t out[4]);

// A static address other devices can reach in the subnet `mask`: not 0.x,
// loopback, multicast or reserved, not the subnet's network or broadcast
// address (masks up to /30).
bool web_host_ip_valid(const uint8_t ip[4], const uint8_t mask[4]);

// Parse "a.b.c.d" (prefix 32) or "a.b.c.d/N" with N = 0..32. Host bits are
// cleared, so "192.168.1.20/24" gives 192.168.1.0 and prefix 24.
bool web_parse_cidr(const char *s, uint8_t ip[4], uint8_t *prefix);

// Longest text form of a sender filter: "255.255.255.255/32".
#define WEB_CIDR_STR_LEN 19

#endif
