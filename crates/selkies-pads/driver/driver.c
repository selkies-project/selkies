/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * The driver of Selkies' virtual gamepads, which runs in Windows' host process for user-mode
 * drivers (UMDF 2) and makes HID devices through Windows' Virtual HID Framework (VHF).
 *
 * It sits as a filter above vhf.sys on one device its INF installs. The server opens that device
 * and plugs gamepads in through it; src/lib.rs of this crate describes the messages, and all that
 * reads their bytes or a game's is there. What is here is whose each gamepad is and how long it
 * lives: it goes with the handle it was plugged in through, by whatever that ends, and with the
 * device's power, since a HID device of VHF's must not outlive its source's.
 *
 * Two locks. `gate` is held over every change of which pads there are, over each report handed in,
 * and across the calls into VHF these make. VHF's callbacks take `lock` alone, as deleting a pad
 * waits for them, and nothing calls VHF or completes a request while it is held.
 */
#define WIN32_NO_STATUS
#include <windows.h>
#undef WIN32_NO_STATUS
#include <ntstatus.h>

#include <wdf.h>

#include <vhf.h>

#include "pads.h"

/* {5B1C6A0E-93D7-4E0B-8F1B-6C2C4D0F7A31}, `INTERFACE` in src/lib.rs. */
static const GUID INTERFACE_GUID = {
    0x5b1c6a0e, 0x93d7, 0x4e0b, {0x8f, 0x1b, 0x6c, 0x2c, 0x4d, 0x0f, 0x7a, 0x31}};
/* The container of the first pad; each has its own, so that none is taken for a part of another. */
static const GUID CONTAINER_GUID = {
    0x5b1c6a0e, 0x93d7, 0x4e0b, {0x8f, 0x1b, 0x6c, 0x2c, 0x4d, 0x0f, 0x7b, 0x00}};

#define PADS_IOCTL(function) \
    CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_READ_DATA | FILE_WRITE_DATA)
#define IOCTL_PLUG PADS_IOCTL(0x900)
#define IOCTL_UNPLUG PADS_IOCTL(0x901)
#define IOCTL_STATE PADS_IOCTL(0x902)
#define IOCTL_OUTPUT PADS_IOCTL(0x903)

/* How many names a place in the table goes through before one comes again. */
#define NAMES 8

struct device;

struct pad {
    struct device *device;
    UCHAR index;
    /* Under `gate`; `owner`, `slot`, and `kind` stay as they are while `vhf` is there. */
    VHFHANDLE vhf;
    WDFFILEOBJECT owner;
    UCHAR slot;
    UCHAR kind;
    UCHAR name;
    /* Under `lock`: the last report handed in, whether VHF has yet to be given it, and whether VHF
     * asks for one. It asks once for each, and reads `sent` until it asks again. */
    UCHAR latest[PADS_LONGEST_REPORT];
    ULONG size;
    BOOLEAN fresh;
    BOOLEAN asked;
    BOOLEAN leaving;
    UCHAR sent[PADS_LONGEST_REPORT];
    HID_XFER_PACKET packet;
    /* Under `lock`: what a game set, and whether the owner has yet to be told. */
    UCHAR output[1][PADS_OUTPUT_SIZE];
    BOOLEAN waits;
};

typedef struct device {
    SRWLOCK gate;
    SRWLOCK lock;
    /* The requests for an output that wait for one. */
    WDFQUEUE waiting;
    /* The way down to vhf.sys, open from the first pad until the device stops. */
    WDFIOTARGET target;
    /* Under `lock`. */
    BOOLEAN powered;
    struct pad pads[PADS];
} DEVICE_CONTEXT;
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DEVICE_CONTEXT, device_of)

typedef struct file {
    /* Under `lock`: its last handle is closed. */
    BOOLEAN closed;
} FILE_CONTEXT;
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(FILE_CONTEXT, file_of)

DRIVER_INITIALIZE DriverEntry;
static EVT_WDF_DRIVER_DEVICE_ADD on_add;
static EVT_WDF_DEVICE_D0_ENTRY on_power;
static EVT_WDF_DEVICE_D0_EXIT on_power_down;
static EVT_WDF_DEVICE_RELEASE_HARDWARE on_release;
static EVT_WDF_DEVICE_FILE_CREATE on_open;
static EVT_WDF_FILE_CLEANUP on_close;
static EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL on_request;
static EVT_WDF_IO_QUEUE_IO_DEFAULT on_other_request;
static EVT_VHF_READY_FOR_NEXT_READ_REPORT on_asked;
static EVT_VHF_ASYNC_OPERATION on_output;
static EVT_VHF_ASYNC_OPERATION on_get_input;
static EVT_VHF_ASYNC_OPERATION on_get_feature;

/* Give VHF the last report, if it asked for one and has not had this one. */
static void submit(struct pad *pad)
{
    BOOLEAN due;

    AcquireSRWLockExclusive(&pad->device->lock);
    due = pad->asked && pad->fresh && !pad->leaving;
    if (due) {
        CopyMemory(pad->sent, pad->latest, pad->size);
        pad->packet.reportBuffer = pad->sent;
        pad->packet.reportBufferLen = pad->size;
        pad->packet.reportId = pad->sent[0];
        pad->asked = FALSE;
        pad->fresh = FALSE;
    }
    ReleaseSRWLockExclusive(&pad->device->lock);

    if (due && !NT_SUCCESS(VhfReadReportSubmit(pad->vhf, &pad->packet))) {
        /* It asks still, and the next state brings this one or a later one. */
        AcquireSRWLockExclusive(&pad->device->lock);
        pad->asked = TRUE;
        pad->fresh = TRUE;
        ReleaseSRWLockExclusive(&pad->device->lock);
    }
}

/* Answer the requests that wait with the outputs that wait, each pad's to its owner. */
static void deliver(struct device *device)
{
    for (;;) {
        WDFREQUEST request = NULL;
        UCHAR output[PADS_OUTPUT_SIZE] = {0};
        PVOID buffer;
        NTSTATUS status;

        AcquireSRWLockExclusive(&device->lock);
        for (ULONG at = 0; at < PADS && request == NULL; at++) {
            struct pad *pad = &device->pads[at];
            if (pad->waits && NT_SUCCESS(WdfIoQueueRetrieveRequestByFileObject(
                                  device->waiting, pad->owner, &request))) {
                CopyMemory(output, pad->output[0], sizeof(output));
                pad->waits = FALSE;
            }
        }
        ReleaseSRWLockExclusive(&device->lock);

        if (request == NULL)
            return;
        status = WdfRequestRetrieveOutputBuffer(request, sizeof(output), &buffer, NULL);
        if (NT_SUCCESS(status))
            CopyMemory(buffer, output, sizeof(output));
        WdfRequestCompleteWithInformation(request, status, NT_SUCCESS(status) ? sizeof(output) : 0);
    }
}

/* Take a pad away. Under `gate`; the games see it unplugged. */
static void unplug(struct pad *pad)
{
    struct device *device = pad->device;

    AcquireSRWLockExclusive(&device->lock);
    pad->leaving = TRUE;
    ReleaseSRWLockExclusive(&device->lock);
    /* Returns once no callback runs for it any more. */
    VhfDelete(pad->vhf, TRUE);
    AcquireSRWLockExclusive(&device->lock);
    pad->vhf = NULL;
    pad->owner = NULL;
    pad->waits = FALSE;
    ReleaseSRWLockExclusive(&device->lock);
}

/* Take the pads of `owner` away, or all of them for NULL. Under `gate`. */
static void unplug_all(struct device *device, WDFFILEOBJECT owner)
{
    for (ULONG at = 0; at < PADS; at++) {
        struct pad *pad = &device->pads[at];
        if (pad->vhf != NULL && (owner == NULL || pad->owner == owner))
            unplug(pad);
    }
}

/* The pad `owner` has in `slot`, or a free place for NULL. Under `gate`. */
static struct pad *find(struct device *device, WDFFILEOBJECT owner, UCHAR slot)
{
    for (ULONG at = 0; at < PADS; at++) {
        struct pad *pad = &device->pads[at];
        if (owner == NULL ? pad->vhf == NULL
                          : pad->vhf != NULL && pad->owner == owner && pad->slot == slot)
            return pad;
    }
    return NULL;
}

/* The handle VHF makes its devices through. Under `gate`. */
static NTSTATUS open_target(struct device *device, HANDLE *file)
{
    WDF_IO_TARGET_OPEN_PARAMS params;
    NTSTATUS status;

    /* Whether it is open is in its handle alone: its state is "started" from its making on. */
    *file = WdfIoTargetWdmGetTargetFileHandle(device->target);
    if (*file != NULL)
        return STATUS_SUCCESS;
    WDF_IO_TARGET_OPEN_PARAMS_INIT_OPEN_BY_FILE(&params, NULL);
    status = WdfIoTargetOpen(device->target, &params);
    if (!NT_SUCCESS(status))
        return status;
    *file = WdfIoTargetWdmGetTargetFileHandle(device->target);
    return *file != NULL ? STATUS_SUCCESS : STATUS_DEVICE_NOT_READY;
}

/* Plug a gamepad of `kind` into `slot` of `owner`. Under `gate`. */
static NTSTATUS plug(struct device *device, WDFFILEOBJECT owner, UCHAR slot, UCHAR kind)
{
    /* Of this pad's place and of the last pad's there: a device that is still on its way out keeps
     * its name, and Windows must not be shown another under it. */
    WCHAR name[] = L"SelkiesPad00";
    struct pads_device what;
    struct pad *pad;
    VHF_CONFIG config;
    HANDLE file;
    NTSTATUS status;

    if (find(device, owner, slot) != NULL)
        return STATUS_DEVICE_ALREADY_ATTACHED;
    pad = find(device, NULL, 0);
    if (pad == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;
    if (!pads_device(kind, &what))
        return STATUS_INVALID_PARAMETER;
    status = open_target(device, &file);
    if (!NT_SUCCESS(status))
        return status;

    pad->name = (UCHAR)((pad->name + 1) % NAMES);
    name[10] = (WCHAR)(L'A' + pad->index);
    name[11] = (WCHAR)(L'0' + pad->name);
    pad->slot = slot;
    pad->kind = kind;
    pad->size = 0;
    pad->fresh = pad->asked = pad->leaving = pad->waits = FALSE;

    VHF_CONFIG_INIT(&config, file, what.descriptor_size, (PUCHAR)what.descriptor);
    config.VhfClientContext = pad;
    config.VendorID = what.vendor;
    config.ProductID = what.product;
    config.VersionNumber = what.version;
    config.ContainerID = CONTAINER_GUID;
    config.ContainerID.Data4[7] = pad->index;
    config.InstanceID = name;
    config.InstanceIDLength = sizeof(name);
    config.HardwareIDs = (PWSTR)what.hardware_ids;
    config.HardwareIDsLength = what.hardware_ids_size;
    config.EvtVhfReadyForNextReadReport = on_asked;
    config.EvtVhfAsyncOperationWriteReport = on_output;
    config.EvtVhfAsyncOperationGetInputReport = on_get_input;
    config.EvtVhfAsyncOperationGetFeature = on_get_feature;

    status = VhfCreate(&config, &pad->vhf);
    if (!NT_SUCCESS(status)) {
        pad->vhf = NULL;
        return status;
    }
    /* The callbacks may come before VhfStart returns. */
    AcquireSRWLockExclusive(&device->lock);
    pad->owner = owner;
    ReleaseSRWLockExclusive(&device->lock);
    status = VhfStart(pad->vhf);
    if (!NT_SUCCESS(status))
        unplug(pad);
    return status;
}

/* Hand a pad its new state. Under `gate`. */
static NTSTATUS take_state(struct pad *pad, const UCHAR *bytes, size_t size)
{
    size_t report = pads_state(pad->kind, bytes, size);

    if (report == 0 || report > sizeof(pad->latest))
        return STATUS_INVALID_PARAMETER;
    AcquireSRWLockExclusive(&pad->device->lock);
    CopyMemory(pad->latest, bytes + 1, report);
    pad->size = (ULONG)report;
    pad->fresh = TRUE;
    ReleaseSRWLockExclusive(&pad->device->lock);
    submit(pad);
    return STATUS_SUCCESS;
}

/* VHF has room for one report. */
static VOID on_asked(PVOID context)
{
    struct pad *pad = context;

    AcquireSRWLockExclusive(&pad->device->lock);
    pad->asked = TRUE;
    ReleaseSRWLockExclusive(&pad->device->lock);
    submit(pad);
}

/* A program wrote an output report. */
static VOID on_output(PVOID context, VHFOPERATIONHANDLE operation, PVOID extra,
                      PHID_XFER_PACKET packet)
{
    struct pad *pad = context;
    bool took;

    UNREFERENCED_PARAMETER(extra);
    AcquireSRWLockExclusive(&pad->device->lock);
    took = pads_output(pad->kind, pad->slot, packet->reportBuffer, packet->reportBufferLen,
                       pad->output, pad->waits != FALSE);
    if (took)
        pad->waits = TRUE;
    ReleaseSRWLockExclusive(&pad->device->lock);
    VhfAsyncOperationComplete(operation, STATUS_SUCCESS);
    if (took)
        deliver(pad->device);
}

/* A program asks for the state instead of waiting for the next one. */
static VOID on_get_input(PVOID context, VHFOPERATIONHANDLE operation, PVOID extra,
                         PHID_XFER_PACKET packet)
{
    struct pad *pad = context;
    NTSTATUS status = STATUS_DEVICE_NOT_READY;

    UNREFERENCED_PARAMETER(extra);
    AcquireSRWLockShared(&pad->device->lock);
    if (pad->size != 0) {
        status = STATUS_INVALID_PARAMETER;
        if (packet->reportId == pad->latest[0] && packet->reportBufferLen >= pad->size) {
            CopyMemory(packet->reportBuffer, pad->latest, pad->size);
            packet->reportBufferLen = pad->size;
            status = STATUS_SUCCESS;
        }
    }
    ReleaseSRWLockShared(&pad->device->lock);
    VhfAsyncOperationComplete(operation, status);
}

/* A program asks for a feature report. */
static VOID on_get_feature(PVOID context, VHFOPERATIONHANDLE operation, PVOID extra,
                           PHID_XFER_PACKET packet)
{
    struct pad *pad = context;
    size_t size = pads_feature(pad->kind, pad->index, packet->reportId, packet->reportBuffer,
                               packet->reportBufferLen);

    UNREFERENCED_PARAMETER(extra);
    if (size != 0)
        packet->reportBufferLen = (ULONG)size;
    VhfAsyncOperationComplete(operation, size != 0 ? STATUS_SUCCESS : STATUS_NOT_SUPPORTED);
}

/* Let the requests of `file` that wait for an output go. */
static void cancel_waiting(struct device *device, WDFFILEOBJECT file)
{
    WDFREQUEST request;

    while (NT_SUCCESS(WdfIoQueueRetrieveRequestByFileObject(device->waiting, file, &request)))
        WdfRequestComplete(request, STATUS_CANCELLED);
}

/* Take every pad away, as the device stops. Their owners hear of it by the requests that waited for
 * an output: each ends, and with it what a server has of the pad. */
static void stop(struct device *device)
{
    WDFREQUEST request;

    AcquireSRWLockExclusive(&device->gate);
    AcquireSRWLockExclusive(&device->lock);
    device->powered = FALSE;
    ReleaseSRWLockExclusive(&device->lock);
    unplug_all(device, NULL);
    ReleaseSRWLockExclusive(&device->gate);
    while (NT_SUCCESS(WdfIoQueueRetrieveNextRequest(device->waiting, &request)))
        WdfRequestComplete(request, STATUS_DEVICE_NOT_CONNECTED);
}

static VOID on_open(WDFDEVICE device, WDFREQUEST request, WDFFILEOBJECT file)
{
    UNREFERENCED_PARAMETER(device);
    /* There is none for an open of the framework's own, which no request follows. */
    if (file != NULL)
        file_of(file)->closed = FALSE;
    WdfRequestComplete(request, STATUS_SUCCESS);
}

/* The last handle of `file` is closed, or its process ended. A request of it may still be on its
 * way: `closed` keeps one from plugging a pad in, or from waiting, after this. */
static VOID on_close(WDFFILEOBJECT file)
{
    struct device *device = device_of(WdfFileObjectGetDevice(file));

    AcquireSRWLockExclusive(&device->gate);
    AcquireSRWLockExclusive(&device->lock);
    file_of(file)->closed = TRUE;
    ReleaseSRWLockExclusive(&device->lock);
    unplug_all(device, file);
    ReleaseSRWLockExclusive(&device->gate);
    cancel_waiting(device, file);
}

/* Whether `file` may have pads: its last handle is open, and the device has its power. */
static BOOLEAN is_served(struct device *device, WDFFILEOBJECT file)
{
    BOOLEAN served;

    AcquireSRWLockShared(&device->lock);
    served = device->powered && !file_of(file)->closed;
    ReleaseSRWLockShared(&device->lock);
    return served;
}

/* Keep a request for an output until there is one. */
static void wait_for_output(struct device *device, WDFFILEOBJECT file, WDFREQUEST request,
                            size_t room)
{
    NTSTATUS status = room < PADS_OUTPUT_SIZE ? STATUS_BUFFER_TOO_SMALL
                      : is_served(device, file) ? STATUS_SUCCESS
                                                : STATUS_DEVICE_NOT_CONNECTED;

    /* The request may end as soon as it is in the queue, and the file with it. */
    WdfObjectReference(file);
    if (NT_SUCCESS(status))
        status = WdfRequestForwardToIoQueue(request, device->waiting);
    if (!NT_SUCCESS(status)) {
        WdfRequestComplete(request, status);
    } else {
        /* One that came in as the file closed or the device stopped was not there to be ended. */
        if (!is_served(device, file))
            cancel_waiting(device, file);
        deliver(device);
    }
    WdfObjectDereference(file);
}

/* Reads and writes, which a filter without this would pass on to vhf.sys. */
static VOID on_other_request(WDFQUEUE queue, WDFREQUEST request)
{
    UNREFERENCED_PARAMETER(queue);
    WdfRequestComplete(request, STATUS_INVALID_DEVICE_REQUEST);
}

static VOID on_request(WDFQUEUE queue, WDFREQUEST request, size_t room, size_t size, ULONG code)
{
    struct device *device = device_of(WdfIoQueueGetDevice(queue));
    WDFFILEOBJECT file = WdfRequestGetFileObject(request);
    PUCHAR bytes = NULL;
    struct pad *pad;
    UCHAR slot, kind;
    NTSTATUS status;

    if (file == NULL) {
        WdfRequestComplete(request, STATUS_INVALID_HANDLE);
        return;
    }
    if (code == IOCTL_OUTPUT) {
        wait_for_output(device, file, request, room);
        return;
    }

    if (size == 0 || !NT_SUCCESS(WdfRequestRetrieveInputBuffer(request, 1, (PVOID *)&bytes, &size))) {
        WdfRequestComplete(request, STATUS_INVALID_PARAMETER);
        return;
    }
    AcquireSRWLockExclusive(&device->gate);
    if (!is_served(device, file)) {
        status = STATUS_DEVICE_NOT_CONNECTED;
    } else if (code == IOCTL_PLUG) {
        switch (pads_plug(bytes, size, &slot, &kind)) {
        case 0:
            status = plug(device, file, slot, kind);
            break;
        case 1:
            status = STATUS_REVISION_MISMATCH;
            break;
        default:
            status = STATUS_INVALID_PARAMETER;
        }
    } else if (code != IOCTL_UNPLUG && code != IOCTL_STATE) {
        /* Not passed on: vhf.sys below would take a client's own descriptor. */
        status = STATUS_INVALID_DEVICE_REQUEST;
    } else if (!pads_slot(bytes, size, &slot)) {
        status = STATUS_INVALID_PARAMETER;
    } else if ((pad = find(device, file, slot)) == NULL) {
        status = STATUS_DEVICE_NOT_CONNECTED;
    } else if (code == IOCTL_STATE) {
        status = take_state(pad, bytes, size);
    } else {
        unplug(pad);
        status = STATUS_SUCCESS;
    }
    ReleaseSRWLockExclusive(&device->gate);
    WdfRequestComplete(request, status);
}

static NTSTATUS on_power(WDFDEVICE handle, WDF_POWER_DEVICE_STATE before)
{
    struct device *device = device_of(handle);

    UNREFERENCED_PARAMETER(before);
    AcquireSRWLockExclusive(&device->lock);
    device->powered = TRUE;
    ReleaseSRWLockExclusive(&device->lock);
    return STATUS_SUCCESS;
}

/* The machine sleeps, or the device stops. */
static NTSTATUS on_power_down(WDFDEVICE handle, WDF_POWER_DEVICE_STATE next)
{
    UNREFERENCED_PARAMETER(next);
    stop(device_of(handle));
    return STATUS_SUCCESS;
}

static NTSTATUS on_release(WDFDEVICE handle, WDFCMRESLIST resources)
{
    struct device *device = device_of(handle);

    UNREFERENCED_PARAMETER(resources);
    stop(device);
    /* No pad is made without power, so nobody opens it meanwhile. */
    if (WdfIoTargetWdmGetTargetFileHandle(device->target) != NULL)
        WdfIoTargetClose(device->target);
    return STATUS_SUCCESS;
}

static NTSTATUS on_add(WDFDRIVER driver, PWDFDEVICE_INIT init)
{
    WDF_FILEOBJECT_CONFIG files;
    WDF_PNPPOWER_EVENT_CALLBACKS power;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_IO_QUEUE_CONFIG queue;
    WDFDEVICE handle;
    struct device *device;
    NTSTATUS status;

    UNREFERENCED_PARAMETER(driver);
    /* vhf.sys below is the device's function driver and owns its power. */
    WdfFdoInitSetFilter(init);

    WDF_FILEOBJECT_CONFIG_INIT(&files, on_open, WDF_NO_EVENT_CALLBACK, on_close);
    /* on_open completes each open itself, so vhf.sys must not be sent its close. */
    files.AutoForwardCleanupClose = WdfFalse;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, FILE_CONTEXT);
    WdfDeviceInitSetFileObjectConfig(init, &files, &attributes);

    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&power);
    power.EvtDeviceD0Entry = on_power;
    power.EvtDeviceD0Exit = on_power_down;
    power.EvtDeviceReleaseHardware = on_release;
    WdfDeviceInitSetPnpPowerEventCallbacks(init, &power);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, DEVICE_CONTEXT);
    status = WdfDeviceCreate(&init, &attributes, &handle);
    if (!NT_SUCCESS(status))
        return status;
    device = device_of(handle);
    InitializeSRWLock(&device->gate);
    InitializeSRWLock(&device->lock);
    for (ULONG at = 0; at < PADS; at++) {
        device->pads[at].device = device;
        device->pads[at].index = (UCHAR)at;
    }

    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = handle;
    status = WdfIoTargetCreate(handle, &attributes, &device->target);
    if (!NT_SUCCESS(status))
        return status;

    /* Not held back while the device has no power, which a driver above the one that owns it must
     * not do: on_request looks at `powered` itself. */
    WDF_IO_QUEUE_CONFIG_INIT(&queue, WdfIoQueueDispatchManual);
    queue.PowerManaged = WdfFalse;
    status = WdfIoQueueCreate(handle, &queue, WDF_NO_OBJECT_ATTRIBUTES, &device->waiting);
    if (!NT_SUCCESS(status))
        return status;
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queue, WdfIoQueueDispatchParallel);
    queue.PowerManaged = WdfFalse;
    queue.EvtIoDeviceControl = on_request;
    queue.EvtIoDefault = on_other_request;
    status = WdfIoQueueCreate(handle, &queue, WDF_NO_OBJECT_ATTRIBUTES, NULL);
    if (!NT_SUCCESS(status))
        return status;

    return WdfDeviceCreateDeviceInterface(handle, &INTERFACE_GUID, NULL);
}

NTSTATUS DriverEntry(PDRIVER_OBJECT driver, PUNICODE_STRING path)
{
    WDF_DRIVER_CONFIG config;

    WDF_DRIVER_CONFIG_INIT(&config, on_add);
    return WdfDriverCreate(driver, path, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
