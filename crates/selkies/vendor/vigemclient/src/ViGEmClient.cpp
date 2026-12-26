/*
MIT License

Copyright (c) 2017-2023 Nefarius Software Solutions e.U. and Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
*/


//
// WinAPI
// 
#include <Windows.h>
#include <SetupAPI.h>
#include <initguid.h>

//
// Driver shared
// 
#include "ViGEm/km/BusShared.h"
#include "ViGEm/Client.h"
#include <winioctl.h>

//
// STL
// 
#include <climits>
#include <cstdlib>
#include <thread>

//
// Internal
// 
#include "Internal.h"



//
// Initializes a virtual gamepad object.
// 
PVIGEM_TARGET FORCEINLINE VIGEM_TARGET_ALLOC_INIT(
	_In_ VIGEM_TARGET_TYPE Type
)
{
	auto target = static_cast<PVIGEM_TARGET>(malloc(sizeof(VIGEM_TARGET)));

	if (!target)
		return nullptr;

	memset(target, 0, sizeof(VIGEM_TARGET));

	target->Size = sizeof(VIGEM_TARGET);
	target->State = VIGEM_TARGET_INITIALIZED;
	target->Type = Type;
	return target;
}

//
// Selkies: make one request of the driver and wait for its answer; the Win32 error, or
// ERROR_SUCCESS. A request refused before it is queued never signals its event, so only a
// pending one is waited for: upstream waits for either, and for the former without end.
// 
static DWORD vigem_internal_request(HANDLE Bus, DWORD IoControlCode, LPVOID Buffer, DWORD Size)
{
	DEVICE_IO_CONTROL_BEGIN;

	if (!lOverlapped.hEvent)
		return GetLastError();

	BOOL done = DeviceIoControl(Bus, IoControlCode, Buffer, Size, nullptr, 0, &transferred, &lOverlapped);

	if (!done && GetLastError() == ERROR_IO_PENDING)
		done = GetOverlappedResult(Bus, &lOverlapped, &transferred, TRUE);

	const DWORD error = done ? ERROR_SUCCESS : GetLastError();

	DEVICE_IO_CONTROL_END;

	return error;
}

PVIGEM_CLIENT vigem_alloc()
{
	const auto driver = static_cast<PVIGEM_CLIENT>(malloc(sizeof(VIGEM_CLIENT)));

	if (!driver)
		return nullptr;

	RtlZeroMemory(driver, sizeof(VIGEM_CLIENT));

	driver->hBusDevice = INVALID_HANDLE_VALUE;

	return driver;
}

void vigem_free(PVIGEM_CLIENT vigem)
{
	free(vigem);
}

VIGEM_ERROR vigem_connect(PVIGEM_CLIENT vigem)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	SP_DEVICE_INTERFACE_DATA deviceInterfaceData = { 0 };
	deviceInterfaceData.cbSize = sizeof(deviceInterfaceData);
	DWORD memberIndex = 0;
	DWORD requiredSize = 0;
	auto error = VIGEM_ERROR_BUS_NOT_FOUND;

	// check for already open handle as re-opening accidentally would destroy all live targets
	if (vigem->hBusDevice != INVALID_HANDLE_VALUE)
	{
		return VIGEM_ERROR_BUS_ALREADY_CONNECTED;
	}

	const auto deviceInfoSet = SetupDiGetClassDevs(
		&GUID_DEVINTERFACE_BUSENUM_VIGEM,
		nullptr,
		nullptr,
		DIGCF_PRESENT | DIGCF_DEVICEINTERFACE
	);

	// enumerate device instances
	while (SetupDiEnumDeviceInterfaces(
		deviceInfoSet,
		nullptr,
		&GUID_DEVINTERFACE_BUSENUM_VIGEM,
		memberIndex++,
		&deviceInterfaceData
	))
	{
		// get required target buffer size
		requiredSize = 0;
		SetupDiGetDeviceInterfaceDetail(deviceInfoSet, &deviceInterfaceData, nullptr, 0, &requiredSize, nullptr);

		// Selkies: no size is no path, and the structure is written to below
		if (requiredSize < sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA))
			continue;

		// allocate target buffer
		const auto detailDataBuffer = static_cast<PSP_DEVICE_INTERFACE_DETAIL_DATA>(malloc(requiredSize));
		if (!detailDataBuffer)
			continue;
		detailDataBuffer->cbSize = sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA);

		// get detail buffer
		if (!SetupDiGetDeviceInterfaceDetail(
			deviceInfoSet,
			&deviceInterfaceData,
			detailDataBuffer,
			requiredSize,
			&requiredSize,
			nullptr
		))
		{
			free(detailDataBuffer);
			error = VIGEM_ERROR_BUS_NOT_FOUND;
			continue;
		}

		// bus found, open it
		vigem->hBusDevice = CreateFile(
			detailDataBuffer->DevicePath,
			GENERIC_READ | GENERIC_WRITE,
			FILE_SHARE_READ | FILE_SHARE_WRITE,
			nullptr,
			OPEN_EXISTING,
			FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OVERLAPPED,
			nullptr
		);

		// check bus open result
		if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		{
			error = VIGEM_ERROR_BUS_ACCESS_FAILED;
			free(detailDataBuffer);
			continue;
		}

		free(detailDataBuffer);

		VIGEM_CHECK_VERSION version;
		VIGEM_CHECK_VERSION_INIT(&version, VIGEM_COMMON_VERSION);

		// send compiled library version to driver to check compatibility
		if (vigem_internal_request(vigem->hBusDevice, IOCTL_VIGEM_CHECK_VERSION, &version, version.Size) == ERROR_SUCCESS)
		{
			error = VIGEM_ERROR_NONE;
			break;
		}

		// Selkies: a bus that is not used is not kept open
		CloseHandle(vigem->hBusDevice);
		vigem->hBusDevice = INVALID_HANDLE_VALUE;
		error = VIGEM_ERROR_BUS_VERSION_MISMATCH;
	}

	SetupDiDestroyDeviceInfoList(deviceInfoSet);

	return error;
}

void vigem_disconnect(PVIGEM_CLIENT vigem)
{
	if (!vigem)
		return;

	if (vigem->hBusDevice != INVALID_HANDLE_VALUE)
	{
		CloseHandle(vigem->hBusDevice);
		vigem->hBusDevice = INVALID_HANDLE_VALUE;
	}

	RtlZeroMemory(vigem, sizeof(VIGEM_CLIENT));
}

PVIGEM_TARGET vigem_target_x360_alloc(void)
{
	const auto target = VIGEM_TARGET_ALLOC_INIT(Xbox360Wired);

	if (!target)
		return nullptr;

	target->VendorId = 0x045E;
	target->ProductId = 0x028E;

	return target;
}

PVIGEM_TARGET vigem_target_ds4_alloc(void)
{
	const auto target = VIGEM_TARGET_ALLOC_INIT(DualShock4Wired);

	if (!target)
		return nullptr;

	target->VendorId = 0x054C;
	target->ProductId = 0x05C4;

	return target;
}

void vigem_target_free(PVIGEM_TARGET target)
{
	free(target);
}

VIGEM_ERROR vigem_target_add(PVIGEM_CLIENT vigem, PVIGEM_TARGET target)
{
	VIGEM_ERROR error = VIGEM_ERROR_NO_FREE_SLOT;
	VIGEM_PLUGIN_TARGET plugin;
	VIGEM_WAIT_DEVICE_READY devReady;

	do
	{
		if (!vigem)
		{
			error = VIGEM_ERROR_BUS_INVALID_HANDLE;
			break;
		}

		if (!target)
		{
			error = VIGEM_ERROR_INVALID_TARGET;
			break;
		}

		if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		{
			error = VIGEM_ERROR_BUS_NOT_FOUND;
			break;
		}

		if (target->State == VIGEM_TARGET_NEW)
		{
			error = VIGEM_ERROR_TARGET_UNINITIALIZED;
			break;
		}

		if (target->State == VIGEM_TARGET_CONNECTED)
		{
			error = VIGEM_ERROR_ALREADY_CONNECTED;
			break;
		}

		//
		// TODO: this is mad stupid, redesign, so that the bus fills the assigned slot
		// 
		for (target->SerialNo = 1; target->SerialNo <= VIGEM_TARGETS_MAX; target->SerialNo++)
		{
			VIGEM_PLUGIN_TARGET_INIT(&plugin, target->SerialNo, target->Type);

			plugin.VendorId = target->VendorId;
			plugin.ProductId = target->ProductId;

			/*
			 * Request plugin of device. This is an inherently asynchronous operation,
			 * which is addressed differently through the history of the driver design.
			 * Pre-v1.17 this request was kept pending until the child was deemed operational
			 * which unfortunately causes synchronization issues on some systems.
			 * Starting with v1.17 "waiting" for full power-up is done with an additional
			 * IOCTL that is sent immediately after and kept pending until the driver
			 * reports that the device can receive report updates. The following section
			 * and error handling is designed to achieve transparent backwards compatibility
			 * to not break applications using the pre-v1.17 client SDK. This is not a 100%
			 * perfect and can cause other functions to fail if called too soon but
			 * hopefully the applications will just ignore these errors and retry ;)
			 */
			//
			// This should return fairly immediately >=v1.17
			// 
			if (vigem_internal_request(vigem->hBusDevice, IOCTL_VIGEM_PLUGIN_TARGET, &plugin, plugin.Size) == ERROR_SUCCESS)
			{
				/*
				 * This function is announced to be blocking/synchronous, a concept that
				 * doesn't reflect the way the bus driver/PNP manager bring child devices
				 * to life. Therefore, we send another IOCTL which will be kept pending
				 * until the bus driver has been notified that the child device has
				 * reached a state that is deemed operational. This request is only
				 * supported on drivers v1.17 or higher, so gracefully cause errors
				 * of this call as a potential success and keep the device plugged in.
				 */
				VIGEM_WAIT_DEVICE_READY_INIT(&devReady, plugin.SerialNo);

				const DWORD waited = vigem_internal_request(
					vigem->hBusDevice, IOCTL_VIGEM_WAIT_DEVICE_READY, &devReady, devReady.Size);

				target->State = VIGEM_TARGET_CONNECTED;

				//
				// Backwards compatibility with version pre-1.17, where this IOCTL doesn't exist
				// 
				if (waited == ERROR_SUCCESS || waited == ERROR_INVALID_PARAMETER)
				{
					error = VIGEM_ERROR_NONE;
					break;
				}

				//
				// Don't leave device connected if the wait call failed
				// 
				vigem_target_remove(vigem, target);
				error = VIGEM_ERROR_TARGET_NOT_PLUGGED_IN;
				break;
			}
		}
	} while (false);

	return error;
}

VIGEM_ERROR vigem_target_remove(PVIGEM_CLIENT vigem, PVIGEM_TARGET target)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	if (!target)
		return VIGEM_ERROR_INVALID_TARGET;

	if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		return VIGEM_ERROR_BUS_NOT_FOUND;

	if (target->State == VIGEM_TARGET_NEW)
		return VIGEM_ERROR_TARGET_UNINITIALIZED;

	if (target->State != VIGEM_TARGET_CONNECTED)
		return VIGEM_ERROR_TARGET_NOT_PLUGGED_IN;

	VIGEM_UNPLUG_TARGET unplug;
	VIGEM_UNPLUG_TARGET_INIT(&unplug, target->SerialNo);

	if (vigem_internal_request(vigem->hBusDevice, IOCTL_VIGEM_UNPLUG_TARGET, &unplug, unplug.Size) != ERROR_SUCCESS)
		return VIGEM_ERROR_REMOVAL_FAILED;

	target->State = VIGEM_TARGET_DISCONNECTED;

	return VIGEM_ERROR_NONE;
}

//
// Selkies: how long a notification request the bus refused waits before it is made again.
// 
#define VIGEM_NOTIFICATION_RETRY_MS 100

//
// Selkies: make one notification request and wait for its answer or for the unregistration,
// whichever is first. TRUE with the answer in the buffer; FALSE once the thread has to end, with
// no request left pending on the buffer or on the overlapped structure.
// 
static BOOL vigem_internal_await_notification(
	PVIGEM_CLIENT Client,
	PVIGEM_TARGET Target,
	DWORD IoControlCode,
	LPVOID Buffer,
	DWORD Size,
	LPOVERLAPPED Overlapped
)
{
	// Cancel event first, so that it wins where both are signaled at once
	const HANDLE waitEvents[] = { Target->CancelNotificationThreadEvent, Overlapped->hEvent };

	while (WaitForSingleObject(Target->CancelNotificationThreadEvent, 0) == WAIT_TIMEOUT)
	{
		DWORD transferred = 0;
		BOOL done = DeviceIoControl(
			Client->hBusDevice, IoControlCode, Buffer, Size, Buffer, Size, &transferred, Overlapped
		);

		if (!done && GetLastError() == ERROR_IO_PENDING)
		{
			const DWORD waited = WaitForMultipleObjects(2, waitEvents, FALSE, INFINITE);

			if (waited != WAIT_OBJECT_0 + 1)
			{
				CancelIoEx(Client->hBusDevice, Overlapped);
				GetOverlappedResult(Client->hBusDevice, Overlapped, &transferred, TRUE);
				return FALSE;
			}

			done = GetOverlappedResult(Client->hBusDevice, Overlapped, &transferred, TRUE);
		}

		if (done)
			return TRUE;

		const DWORD error = GetLastError();

		if (error == ERROR_ACCESS_DENIED || error == ERROR_OPERATION_ABORTED || error == ERROR_INVALID_HANDLE)
			return FALSE;

		WaitForSingleObject(Target->CancelNotificationThreadEvent, VIGEM_NOTIFICATION_RETRY_MS);
	}

	return FALSE;
}

VIGEM_ERROR vigem_target_x360_register_notification(
	PVIGEM_CLIENT vigem,
	PVIGEM_TARGET target,
	PFN_VIGEM_X360_NOTIFICATION notification,
	LPVOID userData
)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	if (!target)
		return VIGEM_ERROR_INVALID_TARGET;

	if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		return VIGEM_ERROR_BUS_NOT_FOUND;

	if (target->SerialNo == 0 || notification == nullptr)
		return VIGEM_ERROR_INVALID_TARGET;

	if (target->Notification == reinterpret_cast<FARPROC>(notification))
		return VIGEM_ERROR_CALLBACK_ALREADY_REGISTERED;

	// Selkies: another callback takes the place of the last one, whose thread ends first
	vigem_target_x360_unregister_notification(target);

	target->Notification = reinterpret_cast<FARPROC>(notification);
	target->NotificationUserData = userData;

	if (target->CancelNotificationThreadEvent == nullptr)
		target->CancelNotificationThreadEvent = CreateEvent(
			nullptr,
			TRUE,
			FALSE,
			nullptr
		);
	else
		ResetEvent(target->CancelNotificationThreadEvent);

	target->NotificationThread = new std::thread{
		[](
		PVIGEM_TARGET _Target,
		PVIGEM_CLIENT _Client,
		PFN_VIGEM_X360_NOTIFICATION _Notification,
		LPVOID _UserData)
		{
			DEVICE_IO_CONTROL_BEGIN;

			XUSB_REQUEST_NOTIFICATION xrn;
			XUSB_REQUEST_NOTIFICATION_INIT(&xrn, _Target->SerialNo);

			while (vigem_internal_await_notification(
				_Client, _Target, IOCTL_XUSB_REQUEST_NOTIFICATION, &xrn, xrn.Size, &lOverlapped))
			{
				_Notification(_Client, _Target, xrn.LargeMotor, xrn.SmallMotor, xrn.LedNumber, _UserData);
			}

			DEVICE_IO_CONTROL_END;
		},
		target, vigem, notification, userData
	};

	return VIGEM_ERROR_NONE;
}

VIGEM_ERROR vigem_target_ds4_register_notification(
	PVIGEM_CLIENT vigem,
	PVIGEM_TARGET target,
	PFN_VIGEM_DS4_NOTIFICATION notification,
	LPVOID userData
)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	if (!target)
		return VIGEM_ERROR_INVALID_TARGET;

	if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		return VIGEM_ERROR_BUS_NOT_FOUND;

	if (target->SerialNo == 0 || notification == nullptr)
		return VIGEM_ERROR_INVALID_TARGET;

	if (target->Notification == reinterpret_cast<FARPROC>(notification))
		return VIGEM_ERROR_CALLBACK_ALREADY_REGISTERED;

	// Selkies: another callback takes the place of the last one, whose thread ends first
	vigem_target_x360_unregister_notification(target);

	target->Notification = reinterpret_cast<FARPROC>(notification);
	target->NotificationUserData = userData;

	if (target->CancelNotificationThreadEvent == nullptr)
		target->CancelNotificationThreadEvent = CreateEvent(
			nullptr,
			TRUE,
			FALSE,
			nullptr
		);
	else
		ResetEvent(target->CancelNotificationThreadEvent);

	target->NotificationThread = new std::thread{
		[](
		PVIGEM_TARGET _Target,
		PVIGEM_CLIENT _Client,
		PFN_VIGEM_DS4_NOTIFICATION _Notification,
		LPVOID _UserData)
		{
			DEVICE_IO_CONTROL_BEGIN;

			DS4_REQUEST_NOTIFICATION ds4rn;
			DS4_REQUEST_NOTIFICATION_INIT(&ds4rn, _Target->SerialNo);

			while (vigem_internal_await_notification(
				_Client, _Target, IOCTL_DS4_REQUEST_NOTIFICATION, &ds4rn, ds4rn.Size, &lOverlapped))
			{
				_Notification(
					_Client, _Target, ds4rn.Report.LargeMotor,
					ds4rn.Report.SmallMotor,
					ds4rn.Report.LightbarColor, _UserData
				);
			}

			DEVICE_IO_CONTROL_END;
		},
		target, vigem, notification, userData
	};

	return VIGEM_ERROR_NONE;
}

void vigem_target_x360_unregister_notification(PVIGEM_TARGET target)
{
	if (target->CancelNotificationThreadEvent != nullptr)
		SetEvent(target->CancelNotificationThreadEvent);

	// Selkies: a callback still running returns before this does, so the caller may free the
	// target, the client, and the user data; a callback must therefore not unregister itself
	if (target->NotificationThread != nullptr)
	{
		target->NotificationThread->join();
		delete target->NotificationThread;
		target->NotificationThread = nullptr;
	}

	if (target->CancelNotificationThreadEvent != nullptr)
	{
		CloseHandle(target->CancelNotificationThreadEvent);
		target->CancelNotificationThreadEvent = nullptr;
	}

	target->Notification = nullptr;
	target->NotificationUserData = nullptr;
}

void vigem_target_ds4_unregister_notification(PVIGEM_TARGET target)
{
	vigem_target_x360_unregister_notification(target); // The same x360_unregister handler works for DS4_unregister also
}

VIGEM_ERROR vigem_target_x360_update(
	PVIGEM_CLIENT vigem,
	PVIGEM_TARGET target,
	XUSB_REPORT report
)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	if (!target)
		return VIGEM_ERROR_INVALID_TARGET;

	if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		return VIGEM_ERROR_BUS_NOT_FOUND;

	if (target->SerialNo == 0)
		return VIGEM_ERROR_INVALID_TARGET;

	XUSB_SUBMIT_REPORT xsr;
	XUSB_SUBMIT_REPORT_INIT(&xsr, target->SerialNo);

	xsr.Report = report;

	const DWORD error = vigem_internal_request(vigem->hBusDevice, IOCTL_XUSB_SUBMIT_REPORT, &xsr, xsr.Size);

	if (error == ERROR_ACCESS_DENIED)
		return VIGEM_ERROR_INVALID_TARGET;

	return VIGEM_ERROR_NONE;
}

VIGEM_ERROR vigem_target_ds4_update_ex(
	PVIGEM_CLIENT vigem,
	PVIGEM_TARGET target,
	DS4_REPORT_EX report
)
{
	if (!vigem)
		return VIGEM_ERROR_BUS_INVALID_HANDLE;

	if (!target)
		return VIGEM_ERROR_INVALID_TARGET;

	if (vigem->hBusDevice == INVALID_HANDLE_VALUE)
		return VIGEM_ERROR_BUS_NOT_FOUND;

	if (target->SerialNo == 0)
		return VIGEM_ERROR_INVALID_TARGET;

	DS4_SUBMIT_REPORT_EX dsr;
	DS4_SUBMIT_REPORT_EX_INIT(&dsr, target->SerialNo);

	dsr.Report = report;

	const DWORD error = vigem_internal_request(vigem->hBusDevice, IOCTL_DS4_SUBMIT_REPORT, &dsr, dsr.Size); // Same IOCTL as the shorter report's, just different size

	if (error == ERROR_ACCESS_DENIED)
		return VIGEM_ERROR_INVALID_TARGET;

	/*
	 * NOTE: this will not happen on v1.16 due to NTSTATUS accidentally been set
	 * as STATUS_SUCCESS when the submitted buffer size wasn't the expected one.
	 * For backwards compatibility this function will silently fail (not cause
	 * report updates) when run with the v1.16 driver. This API was introduced
	 * with v1.17 so it won't affect existing applications built before.
	 */
	if (error == ERROR_INVALID_PARAMETER)
		return VIGEM_ERROR_NOT_SUPPORTED;

	return VIGEM_ERROR_NONE;
}
