/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the dashboard says beside the stream whatever the layout: the toasts
 * for the core's `fileUpload` channel (upload progress and failures,
 * clipboard-image refusals, app commands that did not run), the
 * `printDocument` notice a touch-first client gets, the `clipboardFiles` offer
 * to download what was copied in a Windows desktop, the notice the WebRTC
 * core's `transportAdvice` raises while its media path keeps failing beside a
 * working signaling socket (withdrawn once a session connects, offering the
 * switch to WebSockets where the settings would: dual mode on, not a viewer),
 * that the page only watches since every place to control the session is taken
 * (`limited` in `clientRoleUpdate`),
 * the standing one while an agent is at work on the desktop (`agents`), which
 * pauses it, stops it, and lets it go on,
 * and the mark over the stream while the server finds this page's connection
 * poor (`connection` in `window.stream_client`), which takes no pointer
 * input and sits above the soft keys (`--soft-keys-top`).
 *
 * These listen from the page's root rather than from a panel: a listener that
 * lives in a menu is unmounted whenever that menu is closed, and these
 * arrive while the user is somewhere else in the interface.
 * @module
 */
import { useEffect, useRef, useState, type FocusEvent, type MouseEvent } from "react";
import { toast, Toaster as Sonner } from "sonner";
import { Printer, TriangleAlert, CircleCheck, Info, OctagonX, Loader2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { useTheme } from "@/components/ui/theme-provider";
import { useDashboard } from "@/state/dashboard";
import { computeRenderableSettings, getLastServerSettings, isMobileClient, isViewerUrlMode, onCoreMessage } from "@/utils";
import { switchStreamMode } from "../../../selkies-web-core/lib/mode-switch.ts";
import { STATS_EVENT } from "../../../selkies-web-core/lib/stream-stats.ts";
import { downloadSessionFiles } from "@/lib/session-files";
import { english, t } from "@/i18n";
import { AgentQuestion } from "@/panels/agent-question";
import { agentsOf, type Agents } from "../../../selkies-web-core/lib/agents.ts";
import { copiedFiles } from "../../../selkies-web-core/lib/copied-files.ts";
import { fields, numberOr, stringOr } from "../../../selkies-web-core/lib/narrow.ts";


const TRANSPORT_TOAST_ID = "transport-advice";
const AGENTS_TOAST_ID = "agents";
const ONLY_WATCHES_TOAST_ID = "only-watches";
/** Who came to control the session has to read why nothing they do there has an effect. */
const ONLY_WATCHES_MS = 20000;
/** One offer at a time, as there is one clipboard. */
const COPIED_TOAST_ID = "clipboard-files";
/** How long a copy of files is offered. */
const COPIED_TOAST_MS = 15000;
/** Why a virtual machine takes neither a copy nor an upload; the server refuses an upload with its English text. */
const NO_AGENT = "notifications.machineNoAgent";
/** That is more to read than the other notices are. */
const NO_AGENT_MS = 12000;

/**
 * The toaster, following the theme, with the kit's icons. It is outside the
 * dashboard's root, so it says itself that its keys are not the session's. A
 * toast takes the focus of any press on it, its text included, so that holds
 * for a focus the keyboard brings alone: with one a pointer's press brought,
 * its user types on in the session.
 */
export function Toaster() {
  const { resolvedTheme } = useTheme();
  const [pressed, setPressed] = useState(false);
  const pressing = useRef(false);
  const pressFocused = useRef<EventTarget | null>(null);
  const onMouseDownCapture = () => {
    pressing.current = true;
    setPressed(true);
    setTimeout(() => { pressing.current = false; });
  };
  const onFocusCapture = ({ target }: FocusEvent) => {
    if (pressing.current) pressFocused.current = target;
    // A window that comes back to the front gives the focus to what had it.
    else if (target !== pressFocused.current) setPressed(false);
  };
  return (
    <div onMouseDownCapture={onMouseDownCapture} onFocusCapture={onFocusCapture}>
      <Sonner position="bottom-right" richColors closeButton theme={resolvedTheme} className={pressed ? "toaster group" : "toaster group allow-native-input"}
        containerAriaLabel={t("notifications.title")} toastOptions={{ closeButtonAriaLabel: t("common.close") }}
        icons={{
          success: <CircleCheck className="size-4" />,
          info: <Info className="size-4" />,
          warning: <TriangleAlert className="size-4" />,
          error: <OctagonX className="size-4" />,
          loading: <Loader2 className="size-4 animate-spin" />,
        }}
        style={{ "--normal-bg": "var(--popover)", "--normal-text": "var(--popover-foreground)", "--normal-border": "var(--border)", "--border-radius": "var(--radius)" }}
      />
    </div>
  );
}

/** How long the toaster takes to be done with a toast its cancel button closed; one raised under its name before is lost with it. */
const TOAST_GONE_MS = 400;
/** The agents as the server last told them. */
let agentsTold: Agents = { state: "none", names: [], question: null };

/** Asks something of the agents; the server's answer is the notice that follows. */
function askAgents(action: "pause" | "resume" | "stop"): void {
  window.postMessage({ type: "agentControl", action }, window.location.origin);
}

/** Says who is at work on the desktop, for as long as anyone is or is held back from it. */
function showAgents(agents: Agents): void {
  const { state, names } = agents;
  agentsTold = agents;
  if (state === "none") {
    toast.dismiss(AGENTS_TOAST_ID);
    return;
  }
  const held = state === "paused" || state === "stopped";
  const title = {
    working: () => t("pelorus.agentAtWork", { names: names.join(", ") }),
    waiting: () => t("pelorus.agentWaiting", { names: names.join(", ") }),
    paused: () => t("pelorus.agentsPaused"),
    stopped: () => t("pelorus.agentsStopped"),
  }[state]();
  toast.info(title, {
    id: AGENTS_TOAST_ID,
    duration: Infinity,
    action: { label: t(held ? "pelorus.agentsGoOn" : "pelorus.agentPause"), onClick: (event?: MouseEvent) => {
      // The notice stays: the server's answer changes it.
      event?.preventDefault();
      askAgents(held ? "resume" : "pause");
    } },
    cancel: state === "stopped" ? undefined : { label: t("pelorus.stop"), onClick: () => {
      askAgents("stop");
      setTimeout(() => { showAgents(agentsTold); }, TOAST_GONE_MS);
    } },
  });
}

/**
 * Renders nothing; it only listens. A warning carries an optional translation
 * code (`clipboard*`, `commandFailed`, `machineNoAgent`, `keyboardLock*`); the translator returns
 * the key itself for an unknown code, since a future core may ship new ones,
 * so the raw message is the fallback.
 */
export function Notices() {
  useEffect(() => {
    let viewer = isViewerUrlMode;
    return onCoreMessage((message) => {
      if (message.type === "clientRoleUpdate") {
        viewer = message.role === "viewer";
        if (message.limited === true) toast.info(t("notifications.onlyWatches"), { id: ONLY_WATCHES_TOAST_ID, duration: ONLY_WATCHES_MS });
        return;
      }
      if (message.type === "transportAdvice") {
        if (message.offer !== "websockets") {
          toast.dismiss(TRANSPORT_TOAST_ID);
          return;
        }
        const dualMode = computeRenderableSettings(getLastServerSettings()).enableDualMode || !!window.__SELKIES_DUAL_MODE__;
        const canSwitch = dualMode && !viewer;
        toast.warning(t("notifications.webrtcFailedTitle"), {
          id: TRANSPORT_TOAST_ID,
          duration: Infinity,
          className: "transport-advice",
          description: canSwitch ? t("notifications.webrtcFailedSwitch") : t("notifications.webrtcFailedNoSwitch"),
          action: canSwitch ? { label: t("notifications.switchToWebsockets"), onClick: () => { void switchStreamMode("websockets"); } } : undefined,
        });
        return;
      }
      if (message.type === 'printDocument' && isMobileClient && typeof message.url === 'string') {
        const url: string = message.url;
        // One row in place of a title: the link, the name, the printer mark at the end.
        toast(
          <div className="flex w-full items-center gap-2">
            <Button variant="outline" size="sm" nativeButton={false} render={<a href={url} target="_blank" onClick={() => toast.dismiss(url)} />}>
              {t('sections.printing.openButton')}
            </Button>
            <span className="min-w-0 flex-1 truncate" title={String(message.name)}>{String(message.name)}</span>
            <Printer className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
          </div>,
          { id: url, duration: Infinity, classNames: { content: 'min-w-0 flex-1', title: 'w-full' } },
        );
        return;
      }
      if (message.type === "agents") {
        showAgents(agentsOf(message));
        return;
      }
      if (message.type === "clipboardFiles") {
        const files = copiedFiles(message.files);
        toast(t("files.copiedInSession"), {
          id: COPIED_TOAST_ID,
          duration: COPIED_TOAST_MS,
          description: <span className="line-clamp-3 break-all">{files.map(({ path }) => path.split("/").pop()).join(", ")}</span>,
          action: { label: t("files.download"), onClick: () => downloadSessionFiles(files) },
        });
        return;
      }
      if (message.type !== 'fileUpload') return;
      const upload = fields(message.payload);
const status = stringOr(upload.status), fileName = stringOr(upload.fileName) ?? '', progress = numberOr(upload.progress) ?? 0;
const errMsg = stringOr(upload.message), code = stringOr(upload.code);
      if (status === 'start') {
        toast.loading(t('uploads.uploadingFile', { fileName }), { id: fileName });
      } else if (status === 'progress') {
        // A progress bar to a screen reader, whose user sets how one is told; as text it would be read out at every percent.
        toast.loading(
          <span role="progressbar" aria-live="off" aria-label={t('uploads.uploadingFile', { fileName })} aria-valuenow={progress}>
            <span aria-hidden>{t('uploads.uploadingFileProgress', { fileName, progress })}</span>
          </span>, { id: fileName });
      } else if (status === 'delivering') {
        toast.loading(t(upload.waits === true ? 'uploads.waitingFile' : 'uploads.deliveringFile', { fileName }), { id: fileName });
      } else if (status === 'end') {
        toast.success(t('uploads.uploadSuccessFile', { fileName }), { id: fileName });
      } else if (status === 'error') {
        const lacksAgent = errMsg !== undefined && errMsg === english(NO_AGENT);
        const errorMessage = (lacksAgent ? t(NO_AGENT) : errMsg) || t('notifications.unknownError');
        toast.error(t('uploads.uploadFailedFile', { fileName, errorMessage }), { id: fileName, duration: lacksAgent ? NO_AGENT_MS : undefined });
      } else if (status === 'warning') {
        const codeKey = (typeof code === 'string' && (code.startsWith('clipboard') || code === 'commandFailed' || code === 'machineNoAgent' || code.startsWith('keyboardLock')))
          ? `notifications.${code}` : null;
        const codeMsg = codeKey ? t(codeKey, { detail: errMsg }) : null;
        toast.warning((codeMsg && codeMsg !== codeKey) ? codeMsg : (errMsg || t('notifications.unknownError')), { id: fileName, duration: codeKey === NO_AGENT ? NO_AGENT_MS : undefined });
      }
    });
  }, []);
  return null;
}

const isPoor = () => window.stream_client?.connection === "poor";

/**
 * The poor-connection mark; `ui_show_connection_indicator` hides it. The live
 * region around it is there all along, since a screen reader does not say what
 * a region holds as it comes up.
 */
export function ConnectionIndicator() {
  const { renderable } = useDashboard();
  const [poor, setPoor] = useState(isPoor);
  useEffect(() => {
    const read = () => setPoor(isPoor());
    read();
    window.addEventListener(STATS_EVENT, read);
    return () => window.removeEventListener(STATS_EVENT, read);
  }, []);
  return (
    <div role="status">
      {poor && renderable.connectionIndicator && (
        <div className="connection-indicator pointer-events-none fixed left-5 z-[2040] flex select-none items-center gap-1.5 rounded-md bg-black/55 px-2.5 py-1 text-xs text-white"
          style={{ bottom: "min(calc(var(--soft-keys-top, 0.75rem) + 0.5rem), calc(100% - 2.5rem))" }}>
          <TriangleAlert className="size-3.5 shrink-0 text-[var(--stat-warn)]" aria-hidden />
          {t("notifications.poorConnection")}
        </div>
      )}
    </div>
  );
}

/** The mark, the toaster, and an agent's question together, where the page draws them itself. */
export function PageNotices() {
  return (
    <>
      <ConnectionIndicator />
      <AgentQuestion />
      <Toaster />
    </>
  );
}
