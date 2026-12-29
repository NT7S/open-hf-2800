/*
 * wasm_shim.c — Freestanding WebAssembly wrapper around native/crates/ohf-phy/c_ref/ohf_deep_encode.c.
 *
 * Exports pure i32 functions over fixed static buffers so browser JS and Node.js can load
 * ohfd_encode.wasm directly with WebAssembly.instantiate() — zero Emscripten, zero WASI, zero malloc.
 * Every entrypoint validates integer ranges before narrowing casts so out-of-range callers
 * get an explicit OHFD_ERR_* return code instead of silent wrap-around.
 *
 * Copyright (c) 2026 Jason Milldrum (NT7S) / open-hf-2800 contributors — MIT License
 */
#include <stddef.h>
#include <stdint.h>
#include "ohf_deep_encode.h"

/* Minimal freestanding libc routines required by ohf_deep_encode.c */
size_t strlen(const char *s) {
    size_t n = 0;
    while (s && s[n] != '\0') {
        ++n;
    }
    return n;
}

void *memset(void *dst, int c, size_t n) {
    uint8_t *p = (uint8_t *)dst;
    size_t i;
    for (i = 0; i < n; ++i) {
        p[i] = (uint8_t)c;
    }
    return dst;
}

void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    size_t i;
    for (i = 0; i < n; ++i) {
        d[i] = s[i];
    }
    return dst;
}

/* Fixed static exchange buffers in WASM linear memory */
static char     g_callsign[24];
static char     g_grid[16];
static char     g_str[32];
static uint8_t  g_info[OHFD_INFO_BYTES];
static uint8_t  g_syms[OHFD_TOTAL_SYMBOLS];
static uint64_t g_p38 = 0;
static uint32_t g_crc24 = 0;

#define WASM_EXPORT __attribute__((visibility("default")))

WASM_EXPORT char    *ohfd_wasm_callsign_ptr(void) { return g_callsign; }
WASM_EXPORT char    *ohfd_wasm_grid_ptr(void)     { return g_grid; }
WASM_EXPORT char    *ohfd_wasm_str_ptr(void)      { return g_str; }
WASM_EXPORT uint8_t *ohfd_wasm_info_ptr(void)     { return g_info; }
WASM_EXPORT uint8_t *ohfd_wasm_syms_ptr(void)     { return g_syms; }
WASM_EXPORT uint32_t ohfd_wasm_crc24(void)        { return g_crc24; }

WASM_EXPORT int32_t ohfd_wasm_payload_beacon(uint32_t caps) {
    if (caps > 0xFFu) return OHFD_ERR_PAYLOAD;
    g_str[sizeof(g_str) - 1] = '\0';
    return ohfd_payload_beacon((uint8_t)caps, g_str, &g_p38);
}

WASM_EXPORT uint32_t ohfd_wasm_freq_hz_to_idx(uint32_t freq_hz) {
    return (uint32_t)ohfd_freq_hz_to_idx(freq_hz);
}

WASM_EXPORT int32_t ohfd_wasm_payload_balloon(
    int32_t gps_even_sec, int32_t grid8_suffix, int32_t altitude_m,
    int32_t temp_c, int32_t voltage_mv, int32_t speed_kt
) {
    if (gps_even_sec < OHFD_GPS_STALE || gps_even_sec > 59) return OHFD_ERR_PAYLOAD;
    if (grid8_suffix < -1 || grid8_suffix > 99) return OHFD_ERR_PAYLOAD;
    if (altitude_m < -1 || altitude_m > 42640) return OHFD_ERR_PAYLOAD;
    if (temp_c != OHFD_TEMP_NA && (temp_c < -70 || temp_c > 54)) return OHFD_ERR_PAYLOAD;
    if (voltage_mv < -1 || (voltage_mv >= 0 && (voltage_mv < 1800 || voltage_mv > 5520))) return OHFD_ERR_PAYLOAD;
    if (speed_kt < -1 || speed_kt > 168) return OHFD_ERR_PAYLOAD;
    return ohfd_payload_balloon(
        (int8_t)gps_even_sec, (int8_t)grid8_suffix, altitude_m,
        (int16_t)temp_c, voltage_mv, (int16_t)speed_kt, &g_p38
    );
}

WASM_EXPORT int32_t ohfd_wasm_payload_weather(
    int32_t voltage_dv, int32_t temp_tenths_c, int32_t pressure_hpa,
    int32_t humidity_pct, int32_t wind_kt, uint32_t alarm_flags
) {
    if (voltage_dv < -1 || voltage_dv > 252) return OHFD_ERR_PAYLOAD;
    if (temp_tenths_c != OHFD_TEMP_TENTHS_NA && (temp_tenths_c < -450 || temp_tenths_c > 820)) return OHFD_ERR_PAYLOAD;
    if (pressure_hpa < -1 || (pressure_hpa >= 0 && (pressure_hpa < 930 || pressure_hpa > 1056))) return OHFD_ERR_PAYLOAD;
    if (humidity_pct < -1 || humidity_pct > 100) return OHFD_ERR_PAYLOAD;
    if (wind_kt < -1 || wind_kt > 60) return OHFD_ERR_PAYLOAD;
    if (alarm_flags > 0x1Fu) return OHFD_ERR_PAYLOAD;
    return ohfd_payload_weather(
        (int16_t)voltage_dv, (int16_t)temp_tenths_c, pressure_hpa,
        (int16_t)humidity_pct, (int16_t)wind_kt, (uint8_t)alarm_flags, &g_p38
    );
}

WASM_EXPORT int32_t ohfd_wasm_payload_aprs_telem(
    uint32_t c0, uint32_t c1, uint32_t c2, uint32_t c3, uint32_t digital_bits
) {
    uint8_t ch[4];
    if (c0 > 255u || c1 > 255u || c2 > 255u || c3 > 255u || digital_bits > 0x3Fu) {
        return OHFD_ERR_PAYLOAD;
    }
    ch[0] = (uint8_t)c0;
    ch[1] = (uint8_t)c1;
    ch[2] = (uint8_t)c2;
    ch[3] = (uint8_t)c3;
    return ohfd_payload_aprs_telem(ch, (uint8_t)digital_bits, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_payload_short_text(uint32_t category) {
    if (category > 3u) return OHFD_ERR_PAYLOAD;
    g_str[sizeof(g_str) - 1] = '\0';
    return ohfd_payload_short_text((uint8_t)category, g_str, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_payload_self_spot(
    uint32_t freq_idx, uint32_t mode, uint32_t activity_ref
) {
    if (freq_idx > 0x7FFFu || mode > 0x0Fu || activity_ref > 0x7FFFFu) {
        return OHFD_ERR_PAYLOAD;
    }
    return ohfd_payload_self_spot((uint16_t)freq_idx, (uint8_t)mode, activity_ref, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_payload_precision_pos(
    uint32_t lat_sub7, uint32_t lon_sub7, int32_t course_deg,
    int32_t speed_kt, int32_t voltage_dv, int32_t temp_c, uint32_t check_in_status
) {
    if (lat_sub7 > 0x7Fu || lon_sub7 > 0x7Fu || check_in_status > 0x0Fu) {
        return OHFD_ERR_PAYLOAD;
    }
    if (course_deg < -1 || course_deg > 359) return OHFD_ERR_PAYLOAD;
    if (speed_kt < -1 || speed_kt > 60) return OHFD_ERR_PAYLOAD;
    if (voltage_dv < -1 || voltage_dv > 150) return OHFD_ERR_PAYLOAD;
    if (temp_c != OHFD_TEMP_NA && (temp_c < -40 || temp_c > 80)) return OHFD_ERR_PAYLOAD;
    return ohfd_payload_precision_pos(
        (uint8_t)lat_sub7, (uint8_t)lon_sub7,
        (int16_t)course_deg, (int16_t)speed_kt,
        (int16_t)voltage_dv, (int16_t)temp_c, (uint8_t)check_in_status, &g_p38
    );
}

WASM_EXPORT int32_t ohfd_wasm_payload_page_ack(uint32_t reason) {
    if (reason > 7u) return OHFD_ERR_PAYLOAD;
    g_str[sizeof(g_str) - 1] = '\0';
    return ohfd_payload_page_ack(g_str, (uint8_t)reason, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_payload_emcomm_sitrep(
    uint32_t severity, uint32_t needs_mask, uint32_t headcount_bucket,
    int32_t battery_dv, uint32_t net_freq_idx, uint32_t net_mode
) {
    if (severity > 15u || needs_mask > 15u || headcount_bucket > 15u ||
        battery_dv < -1 || battery_dv > 150 || net_freq_idx > 0x7FFFu || net_mode > 7u) {
        return OHFD_ERR_PAYLOAD;
    }
    return ohfd_payload_emcomm_sitrep(
        (uint8_t)severity, (uint8_t)needs_mask, (uint8_t)headcount_bucket,
        (int16_t)battery_dv, (uint16_t)net_freq_idx, (uint8_t)net_mode, &g_p38
    );
}

WASM_EXPORT int32_t ohfd_wasm_payload_extended_call(uint32_t caps, uint32_t aux11) {
    if (caps > 0xFFu || aux11 > 0x7FFu) return OHFD_ERR_PAYLOAD;
    g_str[sizeof(g_str) - 1] = '\0';
    return ohfd_payload_extended_call(g_str, (uint8_t)caps, (uint16_t)aux11, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_payload_raw35(uint32_t lo32, uint32_t hi3) {
    if (hi3 > 0x07u) return OHFD_ERR_PAYLOAD;
    return ohfd_payload_raw35((((uint64_t)hi3) << 32) | (uint64_t)lo32, &g_p38);
}

WASM_EXPORT int32_t ohfd_wasm_encode(
    uint32_t tier, uint32_t ssid, int32_t power_dbm, uint32_t seq, uint32_t schema
) {
    ohfd_frame_t frame;
    int rc;
    if (tier > OHFD_TIER_120 || ssid > 15u || seq > 7u || schema > 7u) {
        return OHFD_ERR_ARG;
    }
    if (power_dbm != OHFD_POWER_NA && (power_dbm < -30 || power_dbm > 60)) {
        return OHFD_ERR_ARG;
    }
    g_callsign[sizeof(g_callsign) - 1] = '\0';
    g_grid[sizeof(g_grid) - 1] = '\0';

    frame.callsign  = g_callsign;
    frame.ssid      = (uint8_t)ssid;
    frame.grid6     = (g_grid[0] == '\0') ? NULL : g_grid;
    frame.power_dbm = (int8_t)power_dbm;
    frame.seq       = (uint8_t)seq;
    frame.schema    = (uint8_t)schema;
    frame.payload38 = g_p38;

    rc = ohfd_pack_frame(&frame, g_info);
    if (rc != OHFD_OK) {
        return rc;
    }
    g_crc24 = ohfd_crc24q(g_info, OHFD_INFO_BYTES);
    return ohfd_encode_symbols(&frame, (uint8_t)tier, g_syms);
}
