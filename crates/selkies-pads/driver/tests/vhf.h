/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * What driver.c uses of the Windows Driver Kit's vhf.h, written from Microsoft's reference of it
 * for bench.c, which is built where there is no kit. The driver itself is built with the kit's.
 */
#pragma once

typedef PVOID VHFHANDLE;
typedef PVOID VHFOPERATIONHANDLE;

typedef struct _HID_XFER_PACKET {
    PUCHAR reportBuffer;
    ULONG reportBufferLen;
    UCHAR reportId;
} HID_XFER_PACKET, *PHID_XFER_PACKET;

typedef VOID EVT_VHF_READY_FOR_NEXT_READ_REPORT(PVOID context);
typedef VOID EVT_VHF_ASYNC_OPERATION(PVOID context, VHFOPERATIONHANDLE operation, PVOID extra,
                                     PHID_XFER_PACKET packet);
typedef VOID EVT_VHF_CLEANUP(PVOID context);

typedef struct _VHF_CONFIG {
    ULONG Size;
    PVOID VhfClientContext;
    ULONG OperationContextSize;
    HANDLE FileHandle;
    USHORT VendorID;
    USHORT ProductID;
    USHORT VersionNumber;
    GUID ContainerID;
    USHORT InstanceIDLength;
    PWSTR InstanceID;
    USHORT ReportDescriptorLength;
    PUCHAR ReportDescriptor;
    EVT_VHF_READY_FOR_NEXT_READ_REPORT *EvtVhfReadyForNextReadReport;
    EVT_VHF_ASYNC_OPERATION *EvtVhfAsyncOperationGetFeature;
    EVT_VHF_ASYNC_OPERATION *EvtVhfAsyncOperationSetFeature;
    EVT_VHF_ASYNC_OPERATION *EvtVhfAsyncOperationWriteReport;
    EVT_VHF_ASYNC_OPERATION *EvtVhfAsyncOperationGetInputReport;
    EVT_VHF_CLEANUP *EvtVhfCleanup;
    USHORT HardwareIDsLength;
    PWSTR HardwareIDs;
} VHF_CONFIG, *PVHF_CONFIG;

static inline VOID VHF_CONFIG_INIT(PVHF_CONFIG config, HANDLE file, USHORT size, PUCHAR descriptor)
{
    ZeroMemory(config, sizeof(*config));
    config->Size = sizeof(*config);
    config->FileHandle = file;
    config->ReportDescriptorLength = size;
    config->ReportDescriptor = descriptor;
}

NTSTATUS VhfCreate(PVHF_CONFIG config, VHFHANDLE *handle);
NTSTATUS VhfStart(VHFHANDLE handle);
VOID VhfDelete(VHFHANDLE handle, BOOLEAN wait);
NTSTATUS VhfReadReportSubmit(VHFHANDLE handle, PHID_XFER_PACKET packet);
VOID VhfAsyncOperationComplete(VHFOPERATIONHANDLE operation, NTSTATUS status);
