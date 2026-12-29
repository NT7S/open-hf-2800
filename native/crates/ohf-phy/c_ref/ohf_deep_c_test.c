/* Minimal C99 parity harness: prints 172 encoded symbols for 8 schema vectors so Rust tests
 * can compile with gcc -std=c99 -Wall -Wextra -Werror and assert bit-exact parity. */
#include "ohf_deep_encode.h"
#include <stdio.h>

static void emit(const ohfd_frame_t *f, uint8_t tier) {
    uint8_t syms[OHFD_TOTAL_SYMBOLS];
    uint32_t i;
    int rc = ohfd_encode_symbols(f, tier, syms);
    if (rc != OHFD_OK) {
        fprintf(stderr, "encode failed rc=%d\n", rc);
        return;
    }
    for (i = 0; i < OHFD_TOTAL_SYMBOLS; ++i) {
        putchar('0' + syms[i]);
    }
    putchar('\n');
}

int main(void) {
    ohfd_frame_t f;
    uint64_t p38 = 0;
    uint8_t ch[4] = { 12, 128, 255, 0 };

    ohfd_payload_beacon(0x2Bu, "POTA!", &p38);
    f = (ohfd_frame_t){ "NT7S", 0, "CN85kc", 10, 3, 0, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_balloon(46, 47, 12360, -52, 3420, 84, &p38);
    f = (ohfd_frame_t){ "VK2FABC", 11, "QF56od", -10, 7, 1, p38 };
    emit(&f, OHFD_TIER_60);

    ohfd_payload_weather(128, -125, 1052, 68, 14, 0x05u, &p38);
    f = (ohfd_frame_t){ "4U1UN", 13, NULL, OHFD_POWER_NA, 0, 2, p38 };
    emit(&f, OHFD_TIER_120);

    ohfd_payload_aprs_telem(ch, 0x2Au, &p38);
    f = (ohfd_frame_t){ "W0/AA0NT", 7, "DM79lv", -30, 2, 3, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_short_text(1u, "US3186", &p38);
    f = (ohfd_frame_t){ "DL0NGCAT", 15, "JO62qm", 60, 5, 4, p38 };
    emit(&f, OHFD_TIER_60);

    ohfd_payload_self_spot(ohfd_freq_hz_to_idx(14062300u), 0u, OHFD_ACT_POTA_US(3186u), &p38);
    f = (ohfd_frame_t){ "NT7S/P", 0, "CN85kc", 37, 1, 5, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_precision_pos(77u, 31u, 264, 18, 125, 12, 2u, &p38);
    f = (ohfd_frame_t){ "GB100BBC", 9, "IO91wm", 23, 4, 6, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_page_ack("NT7S", 4u, &p38);
    f = (ohfd_frame_t){ "K7ACK", 0, "CN85kb", 37, 1, 7, p38 };
    emit(&f, OHFD_TIER_30);

    ohfd_payload_emcomm_sitrep(2u, 0x05u, 4u, 120, ohfd_freq_hz_to_idx(146520000u), 0u, &p38);
    f = (ohfd_frame_t){ "W7EM", 1, "CN85kc", 30, 2, 7, p38 };
    emit(&f, OHFD_TIER_60);

    ohfd_payload_extended_call("B/P", 0x41u, 0x523u, &p38);
    f = (ohfd_frame_t){ "VP2E/W1A", 15, "FK88lf", 37, 1, 7, p38 };
    emit(&f, OHFD_TIER_120);

    ohfd_payload_raw35(0x555AA1234ULL, &p38);
    f = (ohfd_frame_t){ "K1ABC/P", 1, "FN42gv", 0, 6, 7, p38 };
    emit(&f, OHFD_TIER_60);

    /* PR #174 regression: Top-12 POTA entity idx>=4 (JP=4 -> 0x2007B), odd gps_even_sec, reserved check_in_status */
    if (OHFD_ACT_POTA_ENTITY(4u, 123u) != 0x2007Bu) {
        fprintf(stderr, "POTA JP-0123 ref mismatch: 0x%05X\n", (unsigned)OHFD_ACT_POTA_ENTITY(4u, 123u));
        return 1;
    }
    if (ohfd_payload_self_spot(0u, 0u, OHFD_ACT_POTA_ENTITY(12u, 123u), &p38) != OHFD_ERR_PAYLOAD ||
        ohfd_payload_self_spot(0u, 0u, OHFD_ACT_POTA_ENTITY(0u, 16384u), &p38) != OHFD_ERR_PAYLOAD) {
        fprintf(stderr, "out-of-range POTA entity idx>=12 or num>16383 must fail\n");
        return 1;
    }
    if (ohfd_payload_balloon(47, 10, 12000, -40, 3600, 24, &p38) == OHFD_OK) {
        fprintf(stderr, "odd gps_even_sec 47 must fail\n");
        return 1;
    }
    if (ohfd_payload_precision_pos(10u, 20u, 0, 0, 120, 20, 9u, &p38) == OHFD_OK) {
        fprintf(stderr, "reserved check_in_status 9 must fail\n");
        return 1;
    }
    ohfd_payload_self_spot(ohfd_freq_hz_to_idx(14062300u), 0u, OHFD_ACT_POTA_ENTITY(4u, 123u), &p38);
    f = (ohfd_frame_t){ "JA1ABC", 0, "PM95vq", 30, 2, 5, p38 };
    emit(&f, OHFD_TIER_30);
    return 0;
}
