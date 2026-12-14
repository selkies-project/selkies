/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! \file
//! A Virtual HID Framework device for Selkies' USB tunnel. The server forwards framed reports
//! from the companion app over \\Device\\NamedPipe\\selkies-usb; this driver hands them to VHF.
//!
//! Built with the WDK. See README.md for the wire contract and the HID-only scope.

#include <ntddk.h>
#include <wdf.h>
#include <vhf.h>
#include "protocol.h"

#define SELKIES_USB_PIPE L"\\Device\\NamedPipe\\selkies-usb"

static const UCHAR g_ReportDescriptor[] = {
    0x05, 0x01,       /* Usage Page (Generic Desktop) */
    0x09, 0x06,       /* Usage (Keyboard) */
    0xA1, 0x01,       /* Collection (Application) */
    0x75, 0x08,       /* Report Size (8) */
    0x95, 0x08,       /* Report Count (8) */
    0x09, 0x00,       /* Usage (Undefined) */
    0x81, 0x03,       /* Input (Cnst,Var,Abs) */
    0x95, 0x01,       /* Report Count (1) */
    0x09, 0x00,       /* Usage (Undefined) */
    0x81, 0x02,       /* Input (Data,Var,Abs) */
    0xC0              /* End Collection */
};

static VHFHANDLE g_Vhf = NULL;
static KEVENT g_StopEvent;

static VOID SelkiesEvtReadyForNextReadReport(PVOID Context) {
    UNREFERENCED_PARAMETER(Context);
}

static VOID SelkiesEvtAsyncOperation(
    PVOID Context,
    VHFOPERATIONHANDLE Operation,
    PVOID OperationContext,
    PHID_XFER_PACKET Packet
) {
    UNREFERENCED_PARAMETER(Context);
    UNREFERENCED_PARAMETER(OperationContext);
    UNREFERENCED_PARAMETER(Packet);
    VhfAsyncOperationComplete(Operation, STATUS_NOT_SUPPORTED);
}

static VOID SelkiesSubmitPayload(PUCHAR Payload, ULONG Length) {
    HID_XFER_PACKET packet;
    RtlZeroMemory(&packet, sizeof(packet));
    packet.reportBuffer = Payload;
    packet.reportBufferLen = Length;
    (void)VhfReadReportSubmit(g_Vhf, &packet);
}

static HANDLE SelkiesOpenPipe(VOID) {
    UNICODE_STRING name;
    OBJECT_ATTRIBUTES attributes;
    IO_STATUS_BLOCK iosb;
    HANDLE pipe = NULL;
    NTSTATUS status;

    RtlInitUnicodeString(&name, SELKIES_USB_PIPE);
    InitializeObjectAttributes(&attributes, &name, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);
    status = ZwCreateFile(
        &pipe, GENERIC_READ | SYNCHRONIZE, &attributes, &iosb, NULL, FILE_ATTRIBUTE_NORMAL,
        FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT, NULL, 0
    );
    return NT_SUCCESS(status) ? pipe : NULL;
}

static VOID SelkiesUsbThread(PVOID Context) {
    UNREFERENCED_PARAMETER(Context);
    for (;;) {
        HANDLE pipe = SelkiesOpenPipe();
        if (pipe == NULL) {
            LARGE_INTEGER timeout;
            timeout.QuadPart = -10 * 1000 * 1000;
            if (KeWaitForSingleObject(&g_StopEvent, Executive, KernelMode, FALSE, &timeout) == STATUS_WAIT_0) {
                return;
            }
            continue;
        }

        for (;;) {
            SELKIES_USB_FRAME_HEADER header;
            IO_STATUS_BLOCK iosb;
            NTSTATUS status = ZwReadFile(pipe, NULL, NULL, NULL, &iosb, &header, sizeof(header), NULL, NULL);
            if (!NT_SUCCESS(status) || iosb.Information != sizeof(header)) {
                break;
            }
            if (header.IdLength > SELKIES_USB_MAX_ID || header.PayloadLength > SELKIES_USB_MAX_PAYLOAD) {
                break;
            }

            UCHAR buffer[SELKIES_USB_MAX_ID + SELKIES_USB_MAX_PAYLOAD];
            status = ZwReadFile(pipe, NULL, NULL, NULL, &iosb, buffer,
                                header.IdLength + header.PayloadLength, NULL, NULL);
            if (!NT_SUCCESS(status) || iosb.Information != header.IdLength + header.PayloadLength) {
                break;
            }
            SelkiesSubmitPayload(buffer + header.IdLength, header.PayloadLength);
        }
        ZwClose(pipe);
    }
}

static NTSTATUS SelkiesDeviceAdd(WDFDRIVER Driver, PWDFDEVICE_INIT DeviceInit) {
    UNREFERENCED_PARAMETER(Driver);
    NTSTATUS status;
    WDFDEVICE device;
    WDF_OBJECT_ATTRIBUTES attributes;
    VHF_CONFIG config;
    HANDLE thread = NULL;

    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    VHF_CONFIG_INIT(&config, WdfDeviceWdmGetDeviceObject(device), sizeof(g_ReportDescriptor), (PUCHAR)g_ReportDescriptor);
    config.VendorID = 0x1D50;
    config.ProductID = 0x7011;
    config.VersionNumber = 0x0100;
    config.EvtVhfReadyForNextReadReport = SelkiesEvtReadyForNextReadReport;
    config.EvtVhfAsyncOperationGetFeature = SelkiesEvtAsyncOperation;
    config.EvtVhfAsyncOperationSetFeature = SelkiesEvtAsyncOperation;

    status = VhfCreate(&config, &g_Vhf);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    KeInitializeEvent(&g_StopEvent, NotificationEvent, FALSE);
    status = PsCreateSystemThread(&thread, THREAD_ALL_ACCESS, NULL, NULL, NULL, SelkiesUsbThread, NULL);
    if (!NT_SUCCESS(status)) {
        VhfDelete(g_Vhf, TRUE);
        g_Vhf = NULL;
        return status;
    }
    ZwClose(thread);
    return VhfStart(g_Vhf);
}

static VOID SelkiesDriverUnload(WDFDRIVER Driver) {
    UNREFERENCED_PARAMETER(Driver);
    KeSetEvent(&g_StopEvent, IO_NO_INCREMENT, FALSE);
    if (g_Vhf != NULL) {
        VhfDelete(g_Vhf, TRUE);
        g_Vhf = NULL;
    }
}

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath) {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, SelkiesDeviceAdd);
    config.EvtDriverUnload = SelkiesDriverUnload;
    config.DriverInitFlags = WdfDriverInitNonPnpDriver;
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
