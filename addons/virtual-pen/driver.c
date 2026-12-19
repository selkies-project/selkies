/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! \file
//! A Virtual HID Framework digitizer for the Selkies pen client. Windows 10+ ships vhf.sys,
//! so this driver owns no hardware: it reads framed reports from \\Device\\NamedPipe\\selkies-pen
//! and submits them to VHF as HID input reports.
//!
//! Built with the WDK; the server's user-mode client writes the frames described in report.h.

#include <ntddk.h>
#include <wdf.h>
#include <vhf.h>
#include "report.h"

#define SELKIES_PEN_PIPE L"\\Device\\NamedPipe\\selkies-pen"

static const UCHAR g_ReportDescriptor[] = {
    0x05, 0x0D,       /* Usage Page (Digitizer) */
    0x09, 0x02,       /* Usage (Pen) */
    0xA1, 0x01,       /* Collection (Application) */
    0x85, SELKIES_PEN_REPORT_ID,
    0x09, 0x20,       /* Usage (Stylus) */
    0xA1, 0x00,       /* Collection (Physical) */
    0x09, 0x42,       /* Usage (Tip Switch) */
    0x09, 0x44,       /* Usage (Barrel Switch) */
    0x09, 0x45,       /* Usage (Eraser) */
    0x09, 0x3C,       /* Usage (Invert) */
    0x09, 0x32,       /* Usage (In Range) */
    0x75, 0x01,       /* Report Size (1) */
    0x95, 0x05,       /* Report Count (5) */
    0x81, 0x02,       /* Input (Data,Var,Abs) */
    0x95, 0x03,       /* Report Count (3) */
    0x81, 0x03,       /* Input (Cnst,Var,Abs) */
    0x05, 0x01,       /* Usage Page (Generic Desktop) */
    0x09, 0x30,       /* Usage (X) */
    0x09, 0x31,       /* Usage (Y) */
    0x75, 0x10,       /* Report Size (16) */
    0x95, 0x02,       /* Report Count (2) */
    0x81, 0x02,       /* Input (Data,Var,Abs) */
    0x05, 0x0D,       /* Usage Page (Digitizer) */
    0x09, 0x30,       /* Usage (Tip Pressure) */
    0x75, 0x10,       /* Report Size (16) */
    0x95, 0x01,       /* Report Count (1) */
    0x81, 0x02,       /* Input (Data,Var,Abs) */
    0x09, 0x3D,       /* Usage (X Tilt) */
    0x09, 0x3E,       /* Usage (Y Tilt) */
    0x75, 0x08,       /* Report Size (8) */
    0x95, 0x02,       /* Report Count (2) */
    0x81, 0x02,       /* Input (Data,Var,Abs) */
    0xC0,             /* End Collection */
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

static VOID SelkiesPublishRecord(const PSELKIES_PEN_RECORD Record) {
    UCHAR data[1 + sizeof(SELKIES_HID_PEN_REPORT)];
    HID_XFER_PACKET packet;
    PSELKIES_HID_PEN_REPORT report = (PSELKIES_HID_PEN_REPORT)(data + 1);

    RtlZeroMemory(data, sizeof(data));
    data[0] = SELKIES_PEN_REPORT_ID;
    report->Flags = Record->Flags;
    report->X = (USHORT)Record->X;
    report->Y = (USHORT)Record->Y;
    report->Pressure = Record->Pressure;
    report->TiltX = Record->TiltX;
    report->TiltY = Record->TiltY;

    RtlZeroMemory(&packet, sizeof(packet));
    packet.reportBuffer = data;
    packet.reportBufferLen = sizeof(data);
    (void)VhfReadReportSubmit(g_Vhf, &packet);
}

static HANDLE SelkiesOpenPipe(VOID) {
    UNICODE_STRING name;
    OBJECT_ATTRIBUTES attributes;
    IO_STATUS_BLOCK iosb;
    HANDLE pipe = NULL;
    NTSTATUS status;

    RtlInitUnicodeString(&name, SELKIES_PEN_PIPE);
    InitializeObjectAttributes(&attributes, &name, OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL, NULL);
    status = ZwCreateFile(
        &pipe, GENERIC_READ | SYNCHRONIZE, &attributes, &iosb, NULL, FILE_ATTRIBUTE_NORMAL,
        FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT, NULL, 0
    );
    return NT_SUCCESS(status) ? pipe : NULL;
}

static VOID SelkiesPipeThread(PVOID Context) {
    UNREFERENCED_PARAMETER(Context);
    for (;;) {
        HANDLE pipe = SelkiesOpenPipe();
        if (pipe == NULL) {
            LARGE_INTEGER timeout;
            timeout.QuadPart = -10 * 1000 * 1000; /* one second */
            if (KeWaitForSingleObject(&g_StopEvent, Executive, KernelMode, FALSE, &timeout) == STATUS_WAIT_0) {
                return;
            }
            continue;
        }

        for (;;) {
            SELKIES_PEN_RECORD record;
            IO_STATUS_BLOCK iosb;
            NTSTATUS status = ZwReadFile(pipe, NULL, NULL, NULL, &iosb, &record, sizeof(record), NULL, NULL);
            if (!NT_SUCCESS(status) || iosb.Information != sizeof(record)) {
                break;
            }
            if (record.Magic[0] == 'S' && record.Magic[1] == 'E' && record.Magic[2] == 'L' &&
                record.Magic[3] == 'P' && record.Size == SELKIES_PEN_RECORD_SIZE) {
                SelkiesPublishRecord(&record);
            }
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
    config.ProductID = 0x7010;
    config.VersionNumber = 0x0100;
    config.EvtVhfReadyForNextReadReport = SelkiesEvtReadyForNextReadReport;
    config.EvtVhfAsyncOperationGetFeature = SelkiesEvtAsyncOperation;
    config.EvtVhfAsyncOperationSetFeature = SelkiesEvtAsyncOperation;

    status = VhfCreate(&config, &g_Vhf);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    KeInitializeEvent(&g_StopEvent, NotificationEvent, FALSE);
    status = PsCreateSystemThread(&thread, THREAD_ALL_ACCESS, NULL, NULL, NULL, SelkiesPipeThread, NULL);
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
