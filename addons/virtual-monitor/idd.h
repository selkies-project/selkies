/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

#ifndef SELKIES_VIRTUAL_MONITOR_IDD_H
#define SELKIES_VIRTUAL_MONITOR_IDD_H

/* Interface outline for the Indirect Display Driver that creates the headless monitor. This is
 * a design scaffold: implement these COM interfaces against the WDK's idd.h / CombinedIdd.h,
 * build with the WDK, and sign before installing. Nothing here is compiled by this workspace.
 *
 * The Selkies display path only needs a plug-and-play monitor Windows reports as a normal
 * DISPLAY_DEVICEW; it enumerates and sizes it through Win32 like any physical output.
 */

/* 1. IDIDeviceFactory
 *    - CreateInstance(REFIID riid, void **ppv) -> IDIDevice for one virtual monitor.
 *    - The framework calls this once per device the INF enumerates.
 *
 * 2. IDIDevice
 *    - GetAdapter(IDIAdapter **) : report the adapter given by SetAdapter.
 *    - SetAdapter(IDIAdapter *) : keep it for GetAdapter.
 *    - GetMonitor(IDIMonitor **) : report the monitor given by SetMonitor.
 *    - SetMonitor(IDIMonitor *) : the framework's monitor; report a fixed EDID here.
 *    - QueryDisplayConfig / SetDisplayConfig passthrough for the modes the EDID advertises.
 *
 * 3. IDIAdapter
 *    - GetVendorId / GetDeviceId / GetSubsystemId / GetRevision : identity Windows shows.
 *    - QueryDmaBufCaps / CreateDmaBuf : only if DMA-BUF sharing is warranted; otherwise refuse.
 *
 * 4. Swap chain
 *    - Implement the IDIDevice::CreateSwapChain pipeline the WDK IDD sample defines: map the
 *      framework's buffer into a D3D11 texture, present it on the virtual monitor's timeline.
 *      WGC then captures the composed output as it would any physical display.
 */

/* Fixed EDID identity: one 1920x1080 monitor. The server's own mode setting will ask Windows
 * for other modes at the session's refresh; advertise the ones the swap chain can present. */
#define SELKIES_MONITOR_WIDTH 1920
#define SELKIES_MONITOR_HEIGHT 1080
#define SELKIES_MONITOR_REFRESH_HZ 60

#endif /* SELKIES_VIRTUAL_MONITOR_IDD_H */
