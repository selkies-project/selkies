/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

#ifndef SELKIES_USB_PROTOCOL_H
#define SELKIES_USB_PROTOCOL_H

/* Pipe frames from the host to the driver. Fixed little-endian layout. */
#pragma pack(push, 1)
typedef struct _SELKIES_USB_FRAME_HEADER {
    UCHAR IdLength;       /* length of the device id that follows */
    UCHAR Endpoint;       /* endpoint number, high bit is direction */
    USHORT PayloadLength; /* bytes of report data that follow the id */
} SELKIES_USB_FRAME_HEADER, *PSELKIES_USB_FRAME_HEADER;
#pragma pack(pop)

#define SELKIES_USB_MAX_ID 128
#define SELKIES_USB_MAX_PAYLOAD 1024

#endif /* SELKIES_USB_PROTOCOL_H */
