/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * What driver.c asks of the selkies-pads crate: src/ffi.rs implements it, and src/lib.rs has the
 * messages. A size is in bytes, and a message may be NULL where its size is 0.
 */
#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* The most pads there are at once, and the longest report. */
#define PADS 16
#define PADS_LONGEST_REPORT 64
#define PADS_OUTPUT_SIZE 8

struct pads_device {
    const uint8_t *descriptor;
    const uint16_t *hardware_ids;
    uint16_t descriptor_size;
    uint16_t hardware_ids_size;
    uint16_t vendor;
    uint16_t product;
    uint16_t version;
};

/* The gamepad `kind` as a HID device; false where there is none of that name. */
bool pads_device(uint8_t kind, struct pads_device *out);
/* A message that plugs a gamepad in: 0, or 1 for another version, or 2 for no such message. */
uint32_t pads_plug(const uint8_t *bytes, size_t size, uint8_t *slot, uint8_t *kind);
/* The slot a message names first; false where it names none. */
bool pads_slot(const uint8_t *bytes, size_t size, uint8_t *slot);
/* The size of the input report from the second byte on, 0 where it is not one of `kind`'s. */
size_t pads_state(uint8_t kind, const uint8_t *bytes, size_t size);
/* A feature report, its number first, into `out`; its size, 0 for none. */
size_t pads_feature(uint8_t kind, uint8_t pad, uint8_t number, uint8_t *out, size_t room);
/* What an output report sets, over what `pending` holds where it `waits`; false for nothing. */
bool pads_output(uint8_t kind, uint8_t slot, const uint8_t *bytes, size_t size,
                 uint8_t (*pending)[PADS_OUTPUT_SIZE], bool waits);
