/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The display manager dialog: every detected host display with in-place switch,
 * separate-window and view-only share actions, plus the installed Virtual
 * Display Driver's virtual monitor count, advertised resolution list and
 * driver status. Driver changes call the controller-only `/api/displays/vdd`
 * route, which backs up and rewrites `vdd_settings.xml` and reloads the driver.
 * @module
 */
import * as React from "react";
import { Copy, ExternalLink, Eye, Minus, Monitor, Plus, RefreshCw, Share2, Trash2 } from "lucide-react";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { shareablePageURL } from "../../../selkies-web-core/lib/page-url.ts";
import { errorMessage, fields, hasFields, isRecord, numberOr, stringOr } from "../../../selkies-web-core/lib/narrow.ts";
import { sessionAuthHeaders } from "../../../selkies-web-core/lib/session-token.ts";
import { copyText } from "@/lib/copy-text";
import { getRoutePrefix } from "@/utils";
import { useDashboard } from "@/state/dashboard";
import { t } from "@/i18n";

interface ManagerDisplay {
  id: string;
  number: number;
  name: string;
  adapter: string;
  virtualDisplay: boolean;
  basicDisplay: boolean;
  primary: boolean;
  width: number;
  height: number;
  x: number;
  y: number;
}

interface ManagerResolution {
  width: number;
  height: number;
  refreshRates: number[];
}

type ManagerMode = "manual" | "edid" | "combined";

interface ManagerEdid {
  supported: boolean;
  mode: ManagerMode;
  profilePath: string;
  profileAvailable: boolean;
}

interface ManagerDriver {
  supported: boolean;
  installed: boolean;
  online: boolean;
  editable: boolean;
  count: number;
  minCount: number;
  maxCount: number;
  resolutions: ManagerResolution[];
  edid: ManagerEdid;
  message?: string;
}

interface ManagerState {
  supported: boolean;
  displays: ManagerDisplay[];
  driver: ManagerDriver;
}

const DISPLAYS_PER_PAGE = 4;

/** The look of a disabled button on one that keeps the focus while it is (`focusableWhenDisabled`), which `:disabled` does not match. */
const HELD = "data-disabled:pointer-events-none data-disabled:opacity-50";

function isResolution(value: unknown): value is ManagerResolution {
  if (!hasFields(value, { width: "number", height: "number" })) return false;
  if (!Array.isArray(value.refreshRates)) return false;
  return value.refreshRates.every((rate) => typeof rate === "number" && Number.isFinite(rate));
}

function parseResolution(value: unknown): ManagerResolution | null {
  return isResolution(value) ? value : null;
}

function parseDisplays(value: unknown): ManagerDisplay[] {
  if (!Array.isArray(value)) return [];
  const out: ManagerDisplay[] = [];
  for (const item of value) {
    if (!isRecord(item)) continue;
    const id = stringOr(item.id);
    const number = numberOr(item.number);
    const name = stringOr(item.name);
    const adapter = stringOr(item.adapter);
    const width = numberOr(item.width);
    const height = numberOr(item.height);
    const x = numberOr(item.x);
    const y = numberOr(item.y);
    if (id === undefined || number === undefined || name === undefined
      || width === undefined || height === undefined || x === undefined || y === undefined) continue;
    out.push({
      id, number, name, adapter: adapter ?? name, width, height, x, y,
      virtualDisplay: item.virtualDisplay === true,
      basicDisplay: item.basicDisplay === true,
      primary: item.primary === true,
    });
  }
  return out;
}

function parseMode(value: unknown): ManagerMode {
  return value === "edid" || value === "combined" ? value : "manual";
}

function parseEdid(value: unknown): ManagerEdid {
  const raw = isRecord(value) ? value : {};
  return {
    supported: raw.supported === true,
    mode: parseMode(raw.mode),
    profilePath: stringOr(raw.profilePath) ?? "",
    profileAvailable: raw.profileAvailable === true,
  };
}

function parseDriver(value: unknown): ManagerDriver | null {
  if (!isRecord(value)) return null;
  const count = numberOr(value.count);
  const minCount = numberOr(value.minCount);
  const maxCount = numberOr(value.maxCount);
  if (count === undefined || minCount === undefined || maxCount === undefined) return null;
  const refreshRates = Array.isArray(value.resolutions)
    ? value.resolutions.map(parseResolution).filter((entry): entry is ManagerResolution => entry !== null)
    : [];
  return {
    supported: value.supported === true,
    installed: value.installed === true,
    online: value.online === true,
    editable: value.editable === true,
    count,
    minCount,
    maxCount,
    resolutions: refreshRates,
    edid: parseEdid(value.edid),
    message: stringOr(value.message),
  };
}

function parseManagerState(value: unknown): ManagerState | null {
  if (!isRecord(value)) return null;
  const driver = parseDriver(value.driver);
  if (!driver) return null;
  return {
    supported: value.supported === true,
    displays: parseDisplays(value.displays),
    driver,
  };
}

async function requestDisplays(body?: unknown): Promise<ManagerState> {
  const url = new URL(`${getRoutePrefix()}/api/displays${body === undefined ? "" : "/vdd"}`, window.location.href);
  const response = await fetch(url.href, body === undefined
    ? { credentials: "same-origin", headers: sessionAuthHeaders() }
    : {
        method: "POST",
        credentials: "same-origin",
        headers: sessionAuthHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify(body),
      });
  const reply: unknown = await response.json().catch(() => null);
  const message = stringOr(fields(reply).message);
  if (!response.ok) throw new Error(message || `HTTP ${response.status}`);
  const state = parseManagerState(reply);
  if (!state) throw new Error("The server returned an unexpected display state.");
  return state;
}

/** One detected display row with its switch, separate-window and share actions, each described by the display it is for. */
function DisplayRow({ display, shareAvailable }: { display: ManagerDisplay; shareAvailable: boolean }) {
  const d = useDashboard();
  const nameId = React.useId();
  const label = t("sections.screen.displayButton", { n: display.number });
  const openLabel = t("sections.screen.displayOpenWindowTitle", { n: display.number });
  const current = display.id === d.displayId && !d.gridView;
  const viewShareLabel = t("sections.screen.displayShareView");
  const accessShareLabel = t("sections.screen.displayShareAccess");
  const adapter = display.adapter || display.name;
  const copyShareLink = async (kind: "view" | "access") => {
    // Whoever opens it signs in with what they were given; this page's own token stays here.
    const url = new URL(shareablePageURL());
    if (display.id !== "primary") url.searchParams.set("display", String(display.number));
    if (kind === "view") url.searchParams.set("view", "1");
    const link = url.href;
    if (!await copyText(link, label, t("sections.screen.displayShareFailed"))) return;
    toast.success(t("sections.screen.displayShareCopied"), { description: link, duration: 3000 });
  };
  return (
    <tr className={current ? "display-manager-display-row is-current" : "display-manager-display-row"} data-display-id={display.id}>
      <td>
        <div className="display-manager-display-cell" id={nameId}>
          <Monitor className="size-4 shrink-0" aria-hidden />
          <span className="display-manager-display-name">
            <span className="font-medium">{label}</span>
            <span className="display-manager-device-name">{display.name}</span>
          </span>
          {current ? <Badge variant="green">{t("sections.screen.displayCurrent")}</Badge> : null}
        </div>
      </td>
      <td>
        <Badge variant={display.virtualDisplay ? "secondary" : "outline"} className="display-manager-adapter"
          title={adapter}>
          {adapter}
        </Badge>
      </td>
      <td className="whitespace-nowrap tabular-nums">{display.width}×{display.height}</td>
      <td className="whitespace-nowrap tabular-nums">{display.x}, {display.y}</td>
      <td>
        <div className="display-manager-row-actions">
          <Button variant={current ? "default" : "outline"} size="xs" aria-describedby={nameId}
            onClick={() => { d.switchDisplay(display.id); d.closeDialog(); }}>
            {t("sections.screen.displaySwitchButton")}
          </Button>
          <Button variant="outline" size="icon-xs" onClick={() => d.openDisplayWindow(display.id)}
            aria-label={openLabel} title={openLabel}>
            <ExternalLink className="size-3.5" aria-hidden />
          </Button>
          {shareAvailable ? (
            <>
              <Button variant="outline" size="icon-xs" onClick={() => { void copyShareLink("view"); }}
                aria-label={viewShareLabel} aria-describedby={nameId} title={viewShareLabel}>
                <Eye className="size-3.5" aria-hidden />
              </Button>
              <Button variant="outline" size="icon-xs" onClick={() => { void copyShareLink("access"); }}
                aria-label={accessShareLabel} aria-describedby={nameId} title={accessShareLabel}>
                <Share2 className="size-3.5" aria-hidden />
              </Button>
            </>
          ) : null}
        </div>
      </td>
    </tr>
  );
}

/**
 * The display manager dialog, open while the dashboard's `displays` dialog is
 * active.
 * @param props Whether it is open and how it closes.
 * @returns The dialog, or nothing while closed.
 */
export function DisplayManagerDialog({ open, onClose }: { open: boolean; onClose: () => void }) {
  const d = useDashboard();
  const [state, setState] = React.useState<ManagerState | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [loading, setLoading] = React.useState(true);
  const [busy, setBusy] = React.useState<"count" | "resolutions" | "edid" | null>(null);
  const [draft, setDraft] = React.useState<ManagerResolution[]>([]);
  const [dirty, setDirty] = React.useState(false);
  const [newWidth, setNewWidth] = React.useState("");
  const [newHeight, setNewHeight] = React.useState("");
  const [newRefresh, setNewRefresh] = React.useState("60");
  const [displayPage, setDisplayPage] = React.useState(1);
  const displayCount = state?.displays.length ?? 0;
  const displayPageCount = Math.max(1, Math.ceil(displayCount / DISPLAYS_PER_PAGE));
  const currentDisplayPage = Math.min(displayPage, displayPageCount);
  const visibleDisplays = state
    ? state.displays.slice((currentDisplayPage - 1) * DISPLAYS_PER_PAGE, currentDisplayPage * DISPLAYS_PER_PAGE)
    : [];

  // Counts the questions put to the server: an answer to one that a later one overtook is not shown.
  const asked = React.useRef(0);
  const fetchState = React.useCallback(async () => {
    const question = ++asked.current;
    try {
      const next = await requestDisplays();
      if (question !== asked.current) return;
      setError(null);
      setState(next);
      setDraft(next.driver.resolutions);
      setDirty(false);
    } catch (loadError) {
      if (question === asked.current) setError(errorMessage(loadError));
    } finally {
      setLoading(false);
    }
  }, []);

  const reload = React.useCallback(() => {
    setLoading(true);
    setError(null);
    void fetchState();
  }, [fetchState]);

  React.useEffect(() => {
    if (!open) return undefined;
    const timer = window.setTimeout(reload, 0);
    return () => window.clearTimeout(timer);
  }, [open, reload]);

  const save = React.useCallback(async (payload: Record<string, unknown>, kind: "count" | "resolutions" | "edid") => {
    asked.current++;
    setBusy(kind);
    setError(null);
    try {
      const next = await requestDisplays(payload);
      setState(next);
      setDraft(next.driver.resolutions);
      setDirty(false);
      if (kind === "count") setDisplayPage(1);
    } catch (saveError) {
      setError(errorMessage(saveError));
      toast.error(t("sections.screen.displaySaveFailed"), { description: errorMessage(saveError), duration: 5000 });
    } finally {
      setBusy(null);
    }
  }, []);

  const driver = state?.driver;
  // What a control asks for disables it while it is under way, and may leave it nothing more to do; it keeps the keyboard through both.
  const editable = !!driver && driver.supported && driver.online && driver.editable;
  const canEditDriver = editable && busy === null;
  const canShare = d.renderable.enableSharing && d.renderable.enableShared;
  const showManualResolutions = !driver?.edid.supported || driver.edid.mode !== "edid";
  const modeOptions: Array<{ value: ManagerMode; label: string }> = [
    { value: "edid", label: t("sections.screen.displayModeEdid") },
    { value: "combined", label: t("sections.screen.displayModeCombined") },
    { value: "manual", label: t("sections.screen.displayModeManual") },
  ];

  /** A change with the sizes edited so far, which its answer would put back to the driver's; it takes no empty list. */
  const withDraft = (change: Record<string, unknown>) => (dirty && draft.length > 0 ? { ...change, resolutions: draft } : change);

  const changeCount = (delta: number) => {
    if (!driver || !canEditDriver) return;
    const next = Math.min(driver.maxCount, Math.max(driver.minCount, driver.count + delta));
    if (next === driver.count) return;
    void save(withDraft({ count: next }), "count");
  };

  // The button pressed goes with its row, so the keyboard goes to the next one's, or to the fields that add one.
  const resolutionList = React.useRef<HTMLUListElement>(null);
  const widthField = React.useRef<HTMLInputElement>(null);
  const removedAt = React.useRef<number | null>(null);
  React.useLayoutEffect(() => {
    if (removedAt.current === null) return;
    const left = resolutionList.current?.querySelectorAll("button");
    (left?.[Math.min(removedAt.current, left.length - 1)] ?? widthField.current)?.focus();
    removedAt.current = null;
  }, [draft]);
  const removeResolution = (index: number) => {
    removedAt.current = index;
    setDraft((list) => list.filter((_, i) => i !== index));
    setDirty(true);
  };

  const addResolution = () => {
    const width = Number.parseInt(newWidth, 10);
    const height = Number.parseInt(newHeight, 10);
    const refresh = Number.parseFloat(newRefresh);
    if (!Number.isFinite(width) || !Number.isFinite(height) || !Number.isFinite(refresh)) {
      toast.error(t("sections.screen.displayResolutionInvalid"));
      return;
    }
    if (draft.some((entry) => entry.width === width && entry.height === height)) {
      toast.error(t("sections.screen.displayResolutionDuplicate", { width, height }));
      return;
    }
    setDraft((list) => [...list, { width, height, refreshRates: [refresh] }]);
    setDirty(true);
    setNewWidth("");
    setNewHeight("");
    setNewRefresh("60");
  };

  const driverStatus = !driver || !driver.installed
    ? t("sections.screen.displayDriverNotInstalled")
    : driver.online
      ? t("sections.screen.displayDriverOnline")
      : t("sections.screen.displayDriverOffline");

  return (
    <Dialog open={open} onOpenChange={(nextOpen) => {
      if (!nextOpen) {
        setDisplayPage(1);
        onClose();
      }
    }}>
      <DialogContent className="allow-native-input display-manager-dialog flex max-h-[min(90dvh,720px)] flex-col gap-3 overflow-hidden p-4 sm:max-w-3xl sm:p-5">
        <DialogHeader className="display-manager-header gap-1 pr-8">
          <DialogTitle>{t("sections.screen.displayManagerTitle")}</DialogTitle>
          <DialogDescription className="text-xs">{t("sections.screen.displayManagerDescription")}</DialogDescription>
        </DialogHeader>

        {error ? <p className="display-manager-error" role="alert">{error}</p> : null}
        <p aria-live="polite" className="sr-only">
          {loading ? t("sections.screen.displayLoading") : busy ? t("sections.screen.displayApplying") : ""}
        </p>

        <div className="display-manager-body thin-scroll">
          {loading && !state ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <RefreshCw className="size-4 animate-spin" aria-hidden />
              {t("sections.screen.displayLoading")}
            </div>
          ) : null}

          {state ? (
            <div className="display-manager-sections">
              <section className="display-manager-section" aria-labelledby="display-manager-displays-title">
                <div className="display-manager-section-head">
                  <h3 id="display-manager-displays-title" className="display-manager-section-title">
                    {t("sections.screen.displaySwitcherTitle")}
                  </h3>
                  {driver?.supported ? (
                    <div className="display-manager-count-control" role="group" aria-labelledby="display-manager-count-label">
                      <span className="display-manager-label" id="display-manager-count-label">{t("sections.screen.displayCountLabel")}</span>
                      <Button variant="outline" size="icon-xs" className={HELD} focusableWhenDisabled={editable} aria-label={t("sections.screen.displayDecrease")}
                        title={t("sections.screen.displayDecrease")}
                        onClick={() => changeCount(-1)} disabled={!canEditDriver || driver.count <= driver.minCount}>
                        <Minus className="size-3.5" aria-hidden />
                      </Button>
                      <span className="display-manager-count" aria-live="polite">{driver.count}</span>
                      <Button variant="outline" size="icon-xs" className={HELD} focusableWhenDisabled={editable} aria-label={t("sections.screen.displayIncrease")}
                        title={t("sections.screen.displayIncrease")}
                        onClick={() => changeCount(1)} disabled={!canEditDriver || driver.count >= driver.maxCount}>
                        <Plus className="size-3.5" aria-hidden />
                      </Button>
                      {busy === "count" ? <RefreshCw className="size-3.5 animate-spin text-muted-foreground" aria-hidden /> : null}
                    </div>
                  ) : null}
                </div>
                <div className="display-manager-table-wrap">
                  <table className="display-manager-table">
                    <thead>
                      <tr>
                        <th>{t("sections.screen.displayNameColumn")}</th>
                        <th>{t("sections.screen.displayTypeColumn")}</th>
                        <th>{t("sections.screen.displayResolutionColumn")}</th>
                        <th>{t("sections.screen.displayPositionColumn")}</th>
                        <th className="text-right">{t("sections.screen.displayActionsColumn")}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {visibleDisplays.map((display) => (
                        <DisplayRow key={display.id} display={display} shareAvailable={canShare} />
                      ))}
                      {state.displays.length === 0 ? (
                        <tr>
                          <td colSpan={5} className="text-muted-foreground">{t("sections.screen.displayNoDisplays")}</td>
                        </tr>
                      ) : null}
                    </tbody>
                  </table>
                </div>
                {displayPageCount > 1 ? (
                  <nav className="display-manager-pagination" aria-label={t("sections.screen.displayPaginationLabel")}>
                    {Array.from({ length: displayPageCount }, (_, index) => index + 1).map((page) => (
                      <Button key={page} type="button" variant={page === currentDisplayPage ? "default" : "outline"}
                        size="icon-xs" aria-label={t("sections.screen.displayPageLabel", { n: page })}
                        aria-current={page === currentDisplayPage ? "page" : undefined}
                        onClick={() => setDisplayPage(page)}>
                        {page}
                      </Button>
                    ))}
                  </nav>
                ) : null}
              </section>

              {driver?.supported ? (
                <section className="display-manager-section" aria-labelledby="display-manager-resolutions-title">
                  <div className="display-manager-section-head">
                    <h3 id="display-manager-resolutions-title" className="display-manager-section-title">
                      {t("sections.screen.displayResolutionsLabel")}
                    </h3>
                    <span className={driver.online ? "display-manager-status is-online" : "display-manager-status"}>
                      <span className="display-manager-status-dot" aria-hidden />
                      {driverStatus}
                    </span>
                  </div>
                  {driver.message ? <p className="display-manager-note">{driver.message}</p> : null}
                  {!driver.online || !driver.editable ? (
                    <p className="display-manager-note">{t("sections.screen.displayOnlineRequired")}</p>
                  ) : null}
                  {driver.edid.supported ? (
                    <div className="display-manager-mode">
                      <div className="display-manager-mode-row">
                        <span className="display-manager-label">{t("sections.screen.displayModeSource")}</span>
                        <div className="display-manager-mode-buttons" role="group"
                          aria-label={t("sections.screen.displayModeSource")}>
                          {modeOptions.map((option) => (
                            <Button key={option.value} type="button" size="xs" className={HELD} focusableWhenDisabled={editable}
                              variant={driver.edid.mode === option.value ? "default" : "outline"}
                              aria-pressed={driver.edid.mode === option.value}
                              disabled={!canEditDriver || driver.edid.mode === option.value}
                              onClick={() => { void save(withDraft({ edidMode: option.value }), "edid"); }}>
                              {option.label}
                            </Button>
                          ))}
                          {busy === "edid" ? <RefreshCw className="size-3.5 animate-spin text-muted-foreground" aria-hidden /> : null}
                        </div>
                      </div>
                      {driver.edid.mode === "edid" ? (
                        <p className="display-manager-note">{t("sections.screen.displayModeEdidNote")}</p>
                      ) : null}
                      {driver.edid.mode === "combined" ? (
                        <p className="display-manager-note">{t("sections.screen.displayModeCombinedNote")}</p>
                      ) : null}
                      {driver.edid.mode !== "manual" && !driver.edid.profileAvailable ? (
                        <p className="display-manager-error" role="alert">
                          {t("sections.screen.displayModeEdidMissing", { path: driver.edid.profilePath })}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
                  {showManualResolutions ? (
                    <>
                  {draft.length === 0 ? (
                    <p className="display-manager-note">{t("sections.screen.displayNoResolutions")}</p>
                  ) : (
                    <ul ref={resolutionList} className="display-manager-resolution-list" aria-label={t("sections.screen.displayResolutionsLabel")}>
                      {draft.map((resolution, index) => (
                        <li key={`${resolution.width}x${resolution.height}-${index}`} className="display-manager-resolution-item">
                          <span className="display-manager-resolution-size">{resolution.width}×{resolution.height}</span>
                          <span className="display-manager-resolution-rates">
                            {resolution.refreshRates.map((rate) => `${rate} Hz`).join(", ")}
                          </span>
                          <Button variant="ghost" size="icon-xs" className="display-manager-resolution-remove"
                            aria-label={t("sections.screen.displayRemoveResolution", { width: resolution.width, height: resolution.height })}
                            title={t("sections.screen.displayRemoveResolution", { width: resolution.width, height: resolution.height })}
                            disabled={!canEditDriver}
                            onClick={() => removeResolution(index)}>
                            <Trash2 className="size-3.5" aria-hidden />
                          </Button>
                        </li>
                      ))}
                    </ul>
                  )}
                  <div className="display-manager-add-row">
                    <Input ref={widthField} className="h-7 w-20 px-2 text-xs" inputMode="numeric" placeholder={t("sections.screen.displayWidth")}
                      aria-label={t("sections.screen.displayWidth")} value={newWidth}
                      onChange={(event) => setNewWidth(event.target.value)} disabled={!canEditDriver} />
                    <span className="text-xs text-muted-foreground">×</span>
                    <Input className="h-7 w-20 px-2 text-xs" inputMode="numeric" placeholder={t("sections.screen.displayHeight")}
                      aria-label={t("sections.screen.displayHeight")} value={newHeight}
                      onChange={(event) => setNewHeight(event.target.value)} disabled={!canEditDriver} />
                    <Input className="h-7 w-16 px-2 text-xs" inputMode="decimal" placeholder="Hz"
                      aria-label={t("sections.screen.displayRefresh")} value={newRefresh}
                      onChange={(event) => setNewRefresh(event.target.value)} disabled={!canEditDriver} />
                    <Button variant="outline" size="xs" onClick={addResolution} disabled={!canEditDriver}>
                      <Plus className="size-3.5" aria-hidden />
                      {t("sections.screen.displayAddResolution")}
                    </Button>
                    <Button size="xs" className={HELD} focusableWhenDisabled={editable} onClick={() => { void save({ resolutions: draft }, "resolutions"); }}
                      disabled={!canEditDriver || !dirty || draft.length === 0}>
                      {busy === "resolutions" ? <RefreshCw className="size-3.5 animate-spin" aria-hidden /> : <Copy className="size-3.5" aria-hidden />}
                      {busy === "resolutions" ? t("sections.screen.displayApplying") : t("sections.screen.displayApply")}
                    </Button>
                    <span className="display-manager-note display-manager-restart-note">
                      {t("sections.screen.displayRestartHint")}
                    </span>
                  </div>
                    </>
                  ) : (
                    <span className="display-manager-note display-manager-restart-note">
                      {t("sections.screen.displayRestartHint")}
                    </span>
                  )}
                </section>
              ) : null}
            </div>
          ) : null}
        </div>

        <DialogFooter className="display-manager-footer">
          <Button variant="outline" size="xs" className={HELD} focusableWhenDisabled onClick={reload} disabled={loading || busy !== null}>
            <RefreshCw className={loading ? "size-3.5 animate-spin" : "size-3.5"} aria-hidden />
            {t("sections.screen.displayRefreshButton")}
          </Button>
          <Button variant="outline" size="xs" onClick={() => { setDisplayPage(1); onClose(); }}>
            {t("sections.screen.displayCloseButton")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
