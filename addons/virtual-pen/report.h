/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

#ifndef SELKIES_PEN_REPORT_H
#define SELKIES_PEN_REPORT_H

/* The wire record the user-mode client writes to \\.\pipe\selkies-pen.
 * Fixed little-endian layout, shared with input/pen_win.rs. */
#pragma pack(push, 1)
typedef struct _SELKIES_PEN_RECORD {
    UCHAR Magic[4];        /* "SELP" */
    USHORT Version;        /* 1 */
    USHORT Size;           /* sizeof(SELKIES_PEN_RECORD) == 20 */
    USHORT X;
    USHORT Y;
    USHORT Pressure;       /* 0..65535 */
    CHAR TiltX;            /* -90..90 */
    CHAR TiltY;            /* -90..90 */
    UCHAR Tool;            /* 0 pen, 1 eraser, 2 brush, 3 pencil */
    UCHAR Flags;           /* tip, barrel, eraser, invert, in-range */
    UCHAR Reserved[2];
} SELKIES_PEN_RECORD, *PSELKIES_PEN_RECORD;
#pragma pack(pop)

#define SELKIES_PEN_RECORD_SIZE 20
#define SELKIES_PEN_REPORT_ID 1

/* HID digitizer report the driver hands to VHF, report id first. */
#pragma pack(push, 1)
typedef struct _SELKIES_HID_PEN_REPORT {
    UCHAR ReportId;
    UCHAR Flags;
    USHORT X;
    USHORT Y;
    USHORT Pressure;
    CHAR TiltX;
    CHAR TiltY;
} SELKIES_HID_PEN_REPORT, *PSELKIES_HID_PEN_REPORT;
#pragma pack(pop)

#endif /* SELKIES_PEN_REPORT_H */
