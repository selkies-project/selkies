/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * driver.c, as it is, over stand-ins for the driver framework and VHF: whose each pad is, when it
 * goes, and what reaches whom, on one thread and on many at once. The framework's part is
 * Microsoft's headers with a table of functions of this file behind them, so what the driver
 * passes is held to their types.
 *
 * It shows what the driver does with what it is told. That the framework and VHF behave as their
 * reference says is for a Windows with the driver installed to show (tests/check.ps1).
 */
#include "../driver.c"

#include <stdio.h>
#include <stdlib.h>

#define CHECK(holds) \
    do { \
        if (!(holds)) { \
            fprintf(stderr, "line %d: not so: %s\n", __LINE__, #holds); \
            exit(1); \
        } \
    } while (0)

/* The framework. */

struct request {
    ULONG code;
    UCHAR in[80];
    size_t size;
    UCHAR out[PADS_OUTPUT_SIZE];
    size_t room;
    WDFFILEOBJECT file;
    NTSTATUS status;
    ULONG_PTR written;
    HANDLE done;
    struct request *next;
};

static struct {
    CRITICAL_SECTION lock;
    void *device;
    struct request *waiting;
    WDF_FILEOBJECT_CONFIG files;
    WDF_PNPPOWER_EVENT_CALLBACKS power;
    EVT_WDF_DRIVER_DEVICE_ADD *add;
    EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL *control;
    EVT_WDF_IO_QUEUE_IO_DEFAULT *other;
    size_t context, file_context;
    BOOLEAN filter, interface_there, target_open;
    /* A file whose last handle closes the moment before its request is queued, or after. */
    WDFFILEOBJECT closes_before, closes_after;
} wdf;
static void close_device(WDFFILEOBJECT file);

#define DEVICE ((WDFDEVICE)&wdf)
#define DEFAULT ((WDFQUEUE)&wdf.control)
#define WAITING ((WDFQUEUE)&wdf.waiting)
#define TARGET ((WDFIOTARGET)&wdf.target_open)

/* A file object: its references, one of which is its open handles', and the driver's context. It
 * ends with the last, and stays here after that, so that a late look at it is seen. */
struct file_object {
    volatile LONG references;
    max_align_t context[1];
};
static PVOID NTAPI object_context(PWDF_DRIVER_GLOBALS globals, WDFOBJECT object,
                                  PCWDF_OBJECT_CONTEXT_TYPE_INFO type)
{
    (void)globals;
    (void)type;
    if (object == DEVICE)
        return wdf.device;
    CHECK(((struct file_object *)object)->references > 0);
    return ((struct file_object *)object)->context;
}
static VOID NTAPI reference(PWDF_DRIVER_GLOBALS globals, WDFOBJECT object, PVOID tag, LONG line,
                            PCCH name)
{
    (void)globals, (void)tag, (void)line, (void)name;
    CHECK(InterlockedIncrement(&((struct file_object *)object)->references) > 1);
}
static VOID NTAPI dereference(PWDF_DRIVER_GLOBALS globals, WDFOBJECT object, PVOID tag, LONG line,
                              PCCH name)
{
    (void)globals, (void)tag, (void)line, (void)name;
    CHECK(InterlockedDecrement(&((struct file_object *)object)->references) >= 0);
}
static NTSTATUS NTAPI driver_create(PWDF_DRIVER_GLOBALS globals, PDRIVER_OBJECT driver,
                                    PCUNICODE_STRING path, PWDF_OBJECT_ATTRIBUTES attributes,
                                    PWDF_DRIVER_CONFIG config, WDFDRIVER *out)
{
    (void)globals, (void)driver, (void)path, (void)attributes, (void)out;
    wdf.add = config->EvtDriverDeviceAdd;
    return STATUS_SUCCESS;
}
static VOID NTAPI set_filter(PWDF_DRIVER_GLOBALS globals, PWDFDEVICE_INIT init)
{
    (void)globals, (void)init;
    wdf.filter = TRUE;
}
static VOID NTAPI set_files(PWDF_DRIVER_GLOBALS globals, PWDFDEVICE_INIT init,
                            PWDF_FILEOBJECT_CONFIG config, PWDF_OBJECT_ATTRIBUTES attributes)
{
    (void)globals, (void)init;
    wdf.files = *config;
    wdf.file_context = attributes->ContextTypeInfo->ContextSize;
}
static VOID NTAPI set_power(PWDF_DRIVER_GLOBALS globals, PWDFDEVICE_INIT init,
                            PWDF_PNPPOWER_EVENT_CALLBACKS callbacks)
{
    (void)globals, (void)init;
    wdf.power = *callbacks;
}
static NTSTATUS NTAPI device_create(PWDF_DRIVER_GLOBALS globals, PWDFDEVICE_INIT *init,
                                    PWDF_OBJECT_ATTRIBUTES attributes, WDFDEVICE *device)
{
    (void)globals;
    *init = NULL;
    wdf.device = calloc(1, attributes->ContextTypeInfo->ContextSize);
    *device = DEVICE;
    return STATUS_SUCCESS;
}
static NTSTATUS NTAPI interface_create(PWDF_DRIVER_GLOBALS globals, WDFDEVICE device,
                                       const GUID *guid, PCUNICODE_STRING reference)
{
    (void)globals, (void)device, (void)guid, (void)reference;
    wdf.interface_there = TRUE;
    return STATUS_SUCCESS;
}
static NTSTATUS NTAPI queue_create(PWDF_DRIVER_GLOBALS globals, WDFDEVICE device,
                                   PWDF_IO_QUEUE_CONFIG config, PWDF_OBJECT_ATTRIBUTES attributes,
                                   WDFQUEUE *queue)
{
    (void)globals, (void)device, (void)attributes;
    CHECK(config->PowerManaged == WdfFalse);
    if (config->DefaultQueue) {
        wdf.control = config->EvtIoDeviceControl;
        wdf.other = config->EvtIoDefault;
    } else
        *queue = WAITING;
    return STATUS_SUCCESS;
}
static WDFDEVICE NTAPI queue_device(PWDF_DRIVER_GLOBALS globals, WDFQUEUE queue)
{
    (void)globals, (void)queue;
    return DEVICE;
}
static WDFDEVICE NTAPI file_device(PWDF_DRIVER_GLOBALS globals, WDFFILEOBJECT file)
{
    (void)globals, (void)file;
    return DEVICE;
}
static WDFFILEOBJECT NTAPI request_file(PWDF_DRIVER_GLOBALS globals, WDFREQUEST request)
{
    (void)globals;
    return ((struct request *)request)->file;
}
static NTSTATUS NTAPI request_in(PWDF_DRIVER_GLOBALS globals, WDFREQUEST handle, size_t least,
                                 PVOID *buffer, size_t *size)
{
    struct request *request = (struct request *)handle;
    (void)globals;
    if (request->size < least)
        return STATUS_BUFFER_TOO_SMALL;
    *buffer = request->in;
    *size = request->size;
    return STATUS_SUCCESS;
}
static NTSTATUS NTAPI request_out(PWDF_DRIVER_GLOBALS globals, WDFREQUEST handle, size_t least,
                                  PVOID *buffer, size_t *size)
{
    struct request *request = (struct request *)handle;
    (void)globals, (void)size;
    CHECK(request->room >= least);
    *buffer = request->out;
    return STATUS_SUCCESS;
}
static VOID NTAPI complete_with(PWDF_DRIVER_GLOBALS globals, WDFREQUEST handle, NTSTATUS status,
                                ULONG_PTR written)
{
    struct request *request = (struct request *)handle;
    (void)globals;
    CHECK(request->status == STATUS_PENDING);
    request->written = written;
    request->status = status;
    SetEvent(request->done);
}
static VOID NTAPI complete(PWDF_DRIVER_GLOBALS globals, WDFREQUEST request, NTSTATUS status)
{
    complete_with(globals, request, status, 0);
}
static NTSTATUS NTAPI forward(PWDF_DRIVER_GLOBALS globals, WDFREQUEST handle, WDFQUEUE queue)
{
    struct request *request = (struct request *)handle, **last = &wdf.waiting;
    (void)globals;
    CHECK(queue == WAITING);
    if (wdf.closes_before == request->file) {
        wdf.closes_before = NULL;
        close_device(request->file);
    }
    EnterCriticalSection(&wdf.lock);
    while (*last != NULL)
        last = &(*last)->next;
    *last = request;
    LeaveCriticalSection(&wdf.lock);
    if (wdf.closes_after == request->file) {
        wdf.closes_after = NULL;
        close_device(request->file);
    }
    return STATUS_SUCCESS;
}
static NTSTATUS NTAPI retrieve(PWDF_DRIVER_GLOBALS globals, WDFQUEUE queue, WDFFILEOBJECT file,
                               WDFREQUEST *out)
{
    NTSTATUS status = STATUS_NO_MORE_ENTRIES;
    (void)globals;
    CHECK(queue == WAITING && file != NULL);
    EnterCriticalSection(&wdf.lock);
    for (struct request **at = &wdf.waiting; *at != NULL; at = &(*at)->next)
        if ((*at)->file == file) {
            *out = (WDFREQUEST)*at;
            *at = (*at)->next;
            status = STATUS_SUCCESS;
            break;
        }
    LeaveCriticalSection(&wdf.lock);
    return status;
}
static NTSTATUS NTAPI retrieve_next(PWDF_DRIVER_GLOBALS globals, WDFQUEUE queue, WDFREQUEST *out)
{
    (void)globals;
    CHECK(queue == WAITING);
    EnterCriticalSection(&wdf.lock);
    *out = (WDFREQUEST)wdf.waiting;
    if (wdf.waiting != NULL)
        wdf.waiting = wdf.waiting->next;
    LeaveCriticalSection(&wdf.lock);
    return *out != NULL ? STATUS_SUCCESS : STATUS_NO_MORE_ENTRIES;
}
static NTSTATUS NTAPI target_create(PWDF_DRIVER_GLOBALS globals, WDFDEVICE device,
                                    PWDF_OBJECT_ATTRIBUTES attributes, WDFIOTARGET *target)
{
    (void)globals, (void)device, (void)attributes;
    *target = TARGET;
    return STATUS_SUCCESS;
}
static NTSTATUS NTAPI target_open(PWDF_DRIVER_GLOBALS globals, WDFIOTARGET target,
                                  PWDF_IO_TARGET_OPEN_PARAMS params)
{
    (void)globals, (void)target;
    CHECK(params->Type == WdfIoTargetOpenLocalTargetByFile && !wdf.target_open);
    wdf.target_open = TRUE;
    return STATUS_SUCCESS;
}
static VOID NTAPI target_close(PWDF_DRIVER_GLOBALS globals, WDFIOTARGET target)
{
    (void)globals, (void)target;
    CHECK(wdf.target_open);
    wdf.target_open = FALSE;
}
static HANDLE NTAPI target_file(PWDF_DRIVER_GLOBALS globals, WDFIOTARGET target)
{
    (void)globals, (void)target;
    return wdf.target_open ? (HANDLE)&wdf : NULL;
}

static WDFFUNC functions[512];
const WDFFUNC *WdfFunctions_02015 = functions;
PWDF_DRIVER_GLOBALS WdfDriverGlobals;

static void framework(void)
{
    static const struct { ULONG at; PVOID function; } table[] = {
        {WdfObjectGetTypedContextWorkerTableIndex, object_context},
        {WdfDriverCreateTableIndex, driver_create},
        {WdfFdoInitSetFilterTableIndex, set_filter},
        {WdfDeviceInitSetFileObjectConfigTableIndex, set_files},
        {WdfDeviceInitSetPnpPowerEventCallbacksTableIndex, set_power},
        {WdfDeviceCreateTableIndex, device_create},
        {WdfDeviceCreateDeviceInterfaceTableIndex, interface_create},
        {WdfIoQueueCreateTableIndex, queue_create},
        {WdfIoQueueGetDeviceTableIndex, queue_device},
        {WdfFileObjectGetDeviceTableIndex, file_device},
        {WdfRequestGetFileObjectTableIndex, request_file},
        {WdfRequestRetrieveInputBufferTableIndex, request_in},
        {WdfRequestRetrieveOutputBufferTableIndex, request_out},
        {WdfRequestCompleteTableIndex, complete},
        {WdfRequestCompleteWithInformationTableIndex, complete_with},
        {WdfRequestForwardToIoQueueTableIndex, forward},
        {WdfIoQueueRetrieveRequestByFileObjectTableIndex, retrieve},
        {WdfIoQueueRetrieveNextRequestTableIndex, retrieve_next},
        {WdfObjectReferenceActualTableIndex, reference},
        {WdfObjectDereferenceActualTableIndex, dereference},
        {WdfIoTargetCreateTableIndex, target_create},
        {WdfIoTargetOpenTableIndex, target_open},
        {WdfIoTargetCloseTableIndex, target_close},
        {WdfIoTargetWdmGetTargetFileHandleTableIndex, target_file},
    };
    InitializeCriticalSection(&wdf.lock);
    for (size_t at = 0; at < ARRAYSIZE(table); at++)
        functions[table[at].at] = (WDFFUNC)table[at].function;
}

/* VHF: every device it was asked for, kept after its end so that a late call is seen. */

struct child {
    VHF_CONFIG config;
    WCHAR name[16];
    /* Shared by a callback that runs, alone for the deletion that waits for them. Never
     * initialized, as a program may look before VhfCreate is through: zero is a free lock. */
    SRWLOCK callbacks;
    volatile BOOLEAN started, deleted;
    BOOLEAN owed; /* It asked for a report and has not been given one. */
    UCHAR report[PADS_LONGEST_REPORT];
    ULONG size;
    LONG reports;
};
static struct child children[200000];
static LONG made;
static BOOLEAN start_fails;

NTSTATUS VhfCreate(PVHF_CONFIG config, VHFHANDLE *handle)
{
    struct child *child = &children[InterlockedIncrement(&made) - 1];
    CHECK(child < children + ARRAYSIZE(children) && config->FileHandle == (HANDLE)&wdf);
    CHECK(config->InstanceIDLength <= sizeof(child->name));
    child->config = *config;
    CopyMemory(child->name, config->InstanceID, config->InstanceIDLength);
    for (struct child *other = child - 1; other >= children && other > child - 40; other--)
        CHECK(other->deleted || wcscmp(other->name, child->name) != 0);
    *handle = child;
    return STATUS_SUCCESS;
}
NTSTATUS VhfStart(VHFHANDLE handle)
{
    struct child *child = handle;
    CHECK(!child->started && !child->deleted);
    if (start_fails)
        return STATUS_UNSUCCESSFUL;
    child->started = TRUE;
    return STATUS_SUCCESS;
}
VOID VhfDelete(VHFHANDLE handle, BOOLEAN wait)
{
    struct child *child = handle;
    CHECK(wait);
    AcquireSRWLockExclusive(&child->callbacks);
    CHECK(!child->deleted);
    child->deleted = TRUE;
    ReleaseSRWLockExclusive(&child->callbacks);
}
NTSTATUS VhfReadReportSubmit(VHFHANDLE handle, PHID_XFER_PACKET packet)
{
    struct child *child = handle;
    CHECK(child->started && !child->deleted && child->owed);
    CHECK(packet->reportId == packet->reportBuffer[0]);
    child->owed = FALSE;
    child->size = packet->reportBufferLen;
    CopyMemory(child->report, packet->reportBuffer, packet->reportBufferLen);
    InterlockedIncrement(&child->reports);
    return STATUS_SUCCESS;
}
static __thread NTSTATUS answered;
VOID VhfAsyncOperationComplete(VHFOPERATIONHANDLE operation, NTSTATUS status)
{
    CHECK(operation == (VHFOPERATIONHANDLE)&answered);
    answered = status;
}

/* A program's part: each is a callback, unless the device is gone. */
static void ask(struct child *child)
{
    AcquireSRWLockShared(&child->callbacks);
    if (child->started && !child->deleted && !child->owed) {
        child->owed = TRUE;
        child->config.EvtVhfReadyForNextReadReport(child->config.VhfClientContext);
    }
    ReleaseSRWLockShared(&child->callbacks);
}
static NTSTATUS operate(struct child *child, EVT_VHF_ASYNC_OPERATION *callback, UCHAR *bytes,
                        ULONG *size)
{
    HID_XFER_PACKET packet = {bytes, *size, bytes[0]};
    answered = STATUS_PENDING;
    AcquireSRWLockShared(&child->callbacks);
    if (child->started && !child->deleted) {
        callback(child->config.VhfClientContext, &answered, NULL, &packet);
        CHECK(answered != STATUS_PENDING);
    }
    ReleaseSRWLockShared(&child->callbacks);
    *size = packet.reportBufferLen;
    return answered;
}
static void rumble(struct child *child, UCHAR large, UCHAR small)
{
    UCHAR xbox[9] = {3, 0x0f, 0, 0, large, small, 255, 0, 0};
    ULONG size = sizeof(xbox);
    if (child->started)
        operate(child, child->config.EvtVhfAsyncOperationWriteReport, xbox, &size);
}

/* The server's part. */

static WDFFILEOBJECT open_device(void)
{
    struct request request = {.status = STATUS_PENDING, .done = CreateEventW(NULL, TRUE, FALSE, NULL)};
    struct file_object *object = calloc(1, sizeof(*object) + wdf.file_context);
    WDFFILEOBJECT file = (WDFFILEOBJECT)object;
    object->references = 1;
    wdf.files.EvtDeviceFileCreate(DEVICE, (WDFREQUEST)&request, file);
    CHECK(request.status == STATUS_SUCCESS);
    CloseHandle(request.done);
    return file;
}
static void close_device(WDFFILEOBJECT file)
{
    wdf.files.EvtFileCleanup(file);
    dereference(NULL, file, NULL, 0, NULL);
}
static void begin(struct request *request, WDFFILEOBJECT file, ULONG code, const void *in,
                  size_t size)
{
    ZeroMemory(request, sizeof(*request));
    request->code = code;
    CopyMemory(request->in, in, size);
    request->size = size;
    request->room = code == IOCTL_OUTPUT ? PADS_OUTPUT_SIZE : 0;
    request->file = file;
    request->status = STATUS_PENDING;
    request->done = CreateEventW(NULL, TRUE, FALSE, NULL);
    wdf.control(DEFAULT, (WDFREQUEST)request, request->room, size, code);
}
static NTSTATUS call(WDFFILEOBJECT file, ULONG code, const void *in, size_t size)
{
    struct request request;
    begin(&request, file, code, in, size);
    CHECK(request.status != STATUS_PENDING);
    CloseHandle(request.done);
    return request.status;
}
static NTSTATUS plug_in(WDFFILEOBJECT file, UCHAR slot, UCHAR kind)
{
    UCHAR message[4] = {1, slot, kind, 0};
    return call(file, IOCTL_PLUG, message, sizeof(message));
}
static NTSTATUS move(WDFFILEOBJECT file, UCHAR slot, UCHAR mark)
{
    UCHAR message[18] = {slot, 1, mark};
    return call(file, IOCTL_STATE, message, sizeof(message));
}
static NTSTATUS pull(WDFFILEOBJECT file, UCHAR slot)
{
    return call(file, IOCTL_UNPLUG, &slot, 1);
}
static LONG alive(void)
{
    LONG count = 0;
    for (LONG at = 0; at < made; at++)
        count += !children[at].deleted;
    return count;
}

static void a_pad_is_what_was_asked_for_and_shows_the_last_state(void)
{
    WDFFILEOBJECT file = open_device();
    struct child *pad;
    UCHAR feature[64] = {0x12}, input[64] = {1};
    ULONG size = sizeof(feature);

    CHECK(plug_in(file, 0, 1) == STATUS_SUCCESS);
    pad = &children[made - 1];
    CHECK(pad->started && pad->config.VendorID == 0x045e && pad->config.ProductID == 0x0b12);
    CHECK(wcscmp(pad->config.HardwareIDs, L"HID\\VID_045E&PID_0B12&IG_00") == 0);
    CHECK(pad->config.HardwareIDsLength == 2 * (27 + 1 + 27 + 1 + 1));
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetInputReport, input, &size) ==
          STATUS_DEVICE_NOT_READY);
    CHECK(move(file, 0, 7) == STATUS_SUCCESS && pad->reports == 0);
    CHECK(move(file, 0, 8) == STATUS_SUCCESS);
    ask(pad);
    CHECK(pad->reports == 1 && pad->size == 17 && pad->report[1] == 8);
    ask(pad);
    CHECK(pad->reports == 1);
    CHECK(move(file, 0, 9) == STATUS_SUCCESS && pad->reports == 2 && pad->report[1] == 9);
    size = sizeof(input);
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetInputReport, input, &size) ==
              STATUS_SUCCESS && size == 17 && input[1] == 9);
    size = 16;
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetInputReport, input, &size) ==
          STATUS_INVALID_PARAMETER);
    size = sizeof(feature);
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetFeature, feature, &size) ==
          STATUS_NOT_SUPPORTED);

    CHECK(plug_in(file, 1, 2) == STATUS_SUCCESS);
    pad = &children[made - 1];
    CHECK(pad->config.VendorID == 0x054c && move(file, 1, 7) == STATUS_INVALID_PARAMETER);
    size = sizeof(feature);
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetFeature, feature, &size) ==
              STATUS_SUCCESS && size == 16);
    size = 8;
    CHECK(operate(pad, pad->config.EvtVhfAsyncOperationGetFeature, feature, &size) ==
          STATUS_NOT_SUPPORTED);
    close_device(file);
    CHECK(alive() == 0);
}

static void nobody_reaches_anothers_pad(void)
{
    static const UCHAR other[4] = {2, 0, 1, 0}, long_plug[5] = {1, 0, 1, 0, 0};
    WDFFILEOBJECT one = open_device(), two = open_device();
    struct request first, second;
    struct child *pad;

    CHECK(plug_in(one, 0, 1) == STATUS_SUCCESS);
    pad = &children[made - 1];
    CHECK(plug_in(one, 0, 2) == STATUS_DEVICE_ALREADY_ATTACHED);
    CHECK(move(two, 0, 1) == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(pull(two, 0) == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(plug_in(one, 4, 1) == STATUS_INVALID_PARAMETER);
    CHECK(plug_in(one, 1, 3) == STATUS_INVALID_PARAMETER);
    CHECK(call(one, IOCTL_PLUG, other, 4) == STATUS_REVISION_MISMATCH);
    CHECK(call(one, IOCTL_PLUG, long_plug, 5) == STATUS_INVALID_PARAMETER);
    CHECK(call(one, IOCTL_PLUG, NULL, 0) == STATUS_INVALID_PARAMETER);
    CHECK(call(one, PADS_IOCTL(0x904), other, 4) == STATUS_INVALID_DEVICE_REQUEST);

    begin(&second, two, IOCTL_OUTPUT, NULL, 0);
    rumble(pad, 100, 0);
    CHECK(second.status == STATUS_PENDING);
    rumble(pad, 50, 20);
    begin(&first, one, IOCTL_OUTPUT, NULL, 0);
    CHECK(first.status == STATUS_SUCCESS && first.written == 8);
    CHECK(first.out[0] == 0 && first.out[1] == 1 && first.out[2] == 127 && first.out[3] == 51);
    begin(&first, one, IOCTL_OUTPUT, NULL, 0);
    CHECK(first.status == STATUS_PENDING);
    rumble(pad, 0, 0);
    CHECK(first.status == STATUS_SUCCESS && first.out[2] == 0);

    close_device(two);
    CHECK(second.status == STATUS_CANCELLED && alive() == 1);
    begin(&second, one, IOCTL_OUTPUT, NULL, 0);
    CHECK(second.status == STATUS_PENDING);
    close_device(one);
    CHECK(second.status == STATUS_CANCELLED);
    for (int at = 0; at < 2; at++) {
        one = open_device();
        CHECK(plug_in(one, 0, 1) == STATUS_SUCCESS);
        *(at == 0 ? &wdf.closes_before : &wdf.closes_after) = one;
        begin(&second, one, IOCTL_OUTPUT, NULL, 0);
        CHECK(second.status == STATUS_CANCELLED);
    }
    CHECK(alive() == 0);
}

static void the_table_ends_and_a_pad_that_does_not_start_leaves_no_trace(void)
{
    WDFFILEOBJECT files[5];

    for (int at = 0; at < 5; at++)
        files[at] = open_device();
    for (int at = 0; at < 16; at++)
        CHECK(plug_in(files[at / 4], (UCHAR)(at % 4), 1) == STATUS_SUCCESS);
    CHECK(plug_in(files[4], 0, 1) == STATUS_INSUFFICIENT_RESOURCES);
    CHECK(pull(files[0], 2) == STATUS_SUCCESS && alive() == 15);
    start_fails = TRUE;
    CHECK(plug_in(files[4], 0, 1) == STATUS_UNSUCCESSFUL && alive() == 15);
    start_fails = FALSE;
    CHECK(plug_in(files[4], 0, 1) == STATUS_SUCCESS);
    for (int at = 0; at < 5; at++)
        close_device(files[at]);
    CHECK(alive() == 0);
}

static void sleep_takes_the_pads_and_the_server_plugs_them_in_again(void)
{
    WDFFILEOBJECT file = open_device();
    WCHAR before[16];
    struct request output;

    CHECK(plug_in(file, 3, 1) == STATUS_SUCCESS);
    begin(&output, file, IOCTL_OUTPUT, NULL, 0);
    CHECK(output.status == STATUS_PENDING);
    wcscpy(before, children[made - 1].name);
    CHECK(wdf.power.EvtDeviceD0Exit(DEVICE, WdfPowerDeviceD3) == STATUS_SUCCESS);
    CHECK(alive() == 0 && move(file, 3, 1) == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(plug_in(file, 3, 1) == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(output.status == STATUS_DEVICE_NOT_CONNECTED);
    begin(&output, file, IOCTL_OUTPUT, NULL, 0);
    CHECK(output.status == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(wdf.power.EvtDeviceD0Entry(DEVICE, WdfPowerDeviceD3) == STATUS_SUCCESS);
    CHECK(move(file, 3, 1) == STATUS_DEVICE_NOT_CONNECTED);
    CHECK(plug_in(file, 3, 1) == STATUS_SUCCESS && wcscmp(before, children[made - 1].name) != 0);

    CHECK(wdf.power.EvtDeviceD0Exit(DEVICE, WdfPowerDeviceD3Final) == STATUS_SUCCESS);
    CHECK(wdf.power.EvtDeviceReleaseHardware(DEVICE, NULL) == STATUS_SUCCESS);
    CHECK(alive() == 0 && !wdf.target_open);
    CHECK(wdf.power.EvtDeviceD0Entry(DEVICE, WdfPowerDeviceD3Final) == STATUS_SUCCESS);
    CHECK(plug_in(file, 3, 2) == STATUS_SUCCESS && wdf.target_open);
    close_device(file);
}

static volatile LONG running = 1;

/* A server that comes, plays, and dies in the middle of it. */
static DWORD WINAPI serve(LPVOID seed)
{
    unsigned random = (unsigned)(ULONG_PTR)seed;
    while (running) {
        WDFFILEOBJECT file = open_device();
        struct request *output = calloc(1, sizeof(*output));
        begin(output, file, IOCTL_OUTPUT, NULL, 0);
        for (int turn = 0; turn < 40; turn++) {
            random = random * 1103515245 + 12345;
            UCHAR slot = (random >> 16) % 4;
            switch ((random >> 20) % 8) {
            case 0:
            case 1:
                plug_in(file, slot, 1);
                break;
            case 2:
                pull(file, slot);
                break;
            default:
                move(file, slot, (UCHAR)turn);
            }
            /* Not the status, which is there before the last touch of the request. */
            if (WaitForSingleObject(output->done, 0) == WAIT_OBJECT_0) {
                /* An output, or the word that the device stopped. */
                CHECK(output->status == STATUS_SUCCESS ? output->out[0] < 4
                                                       : output->status == STATUS_CANCELLED ||
                                                             output->status == STATUS_DEVICE_NOT_CONNECTED);
                CloseHandle(output->done);
                begin(output, file, IOCTL_OUTPUT, NULL, 0);
            }
        }
        close_device(file);
        CHECK(WaitForSingleObject(output->done, 5000) == WAIT_OBJECT_0);
        CloseHandle(output->done);
        free(output);
        free(file);
    }
    return 0;
}
/* The programs that read and shake the newest pads. */
static DWORD WINAPI play(LPVOID seed)
{
    unsigned random = (unsigned)(ULONG_PTR)seed;
    while (running) {
        LONG last = made;
        random = random * 1103515245 + 12345;
        struct child *pad = &children[max(0, last - 1 - (LONG)((random >> 16) % 20))];
        ask(pad);
        rumble(pad, (UCHAR)random, 1);
    }
    return 0;
}
/* A machine that sleeps often. */
static DWORD WINAPI doze(LPVOID unused)
{
    (void)unused;
    while (running) {
        Sleep(20);
        wdf.power.EvtDeviceD0Exit(DEVICE, WdfPowerDeviceD3);
        CHECK(alive() == 0);
        wdf.power.EvtDeviceD0Entry(DEVICE, WdfPowerDeviceD3);
    }
    return 0;
}
static void many_at_once_leave_nothing_behind(void)
{
    HANDLE threads[7];
    LONG before = made;

    for (int at = 0; at < 4; at++)
        threads[at] = CreateThread(NULL, 0, serve, (LPVOID)(ULONG_PTR)(at + 1), 0, NULL);
    for (int at = 4; at < 6; at++)
        threads[at] = CreateThread(NULL, 0, play, (LPVOID)(ULONG_PTR)(at + 1), 0, NULL);
    threads[6] = CreateThread(NULL, 0, doze, NULL, 0, NULL);
    for (int at = 0; at < 100 && made < (LONG)ARRAYSIZE(children) - 5000; at++)
        Sleep(50);
    running = 0;
    CHECK(WaitForMultipleObjects(7, threads, TRUE, 10000) == WAIT_OBJECT_0);
    CHECK(alive() == 0 && wdf.waiting == NULL);
    printf("  %ld pads came and went\n", (long)(made - before));
}

int main(void)
{
    framework();
    CHECK(DriverEntry(NULL, NULL) == STATUS_SUCCESS && wdf.add(NULL, NULL) == STATUS_SUCCESS);
    CHECK(wdf.other != NULL && wdf.filter && wdf.interface_there && wdf.files.AutoForwardCleanupClose == WdfFalse);
    CHECK(wdf.power.EvtDeviceD0Entry(DEVICE, WdfPowerDeviceD3Final) == STATUS_SUCCESS);
#define RUN(test) (printf("%s\n", #test), fflush(stdout), test())
    RUN(a_pad_is_what_was_asked_for_and_shows_the_last_state);
    RUN(nobody_reaches_anothers_pad);
    RUN(the_table_ends_and_a_pad_that_does_not_start_leaves_no_trace);
    RUN(sleep_takes_the_pads_and_the_server_plugs_them_in_again);
    RUN(many_at_once_leave_nothing_behind);
    printf("all hold\n");
    return 0;
}
