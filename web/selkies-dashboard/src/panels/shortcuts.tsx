/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import { Fragment, useEffect, useState } from "react";
import { Kbd, KbdGroup } from "@/components/ui/kbd";
import { SwitchRow } from "@/panels/controls";
import { computeRenderableSettings, getLastServerSettings, getPrefixedKey, onCoreMessage, storeItem } from "@/utils";
import { t } from "@/i18n";
import { PROJECT_URL, useDashboard } from "@/state/dashboard";
import { isApplePlatform } from "../../../selkies-web-core/lib/util.ts";

/**
 * The keyboard shortcuts: the core-owned chords as dense rows of keys and the
 * switch that hands them to the session instead; and the citation link the
 * layouts put at their foot, with the line crediting Selkies above it where
 * the dashboard or the installed app goes by another name.
 * @module
 */

/** The chord that leads the keyboard from the stream to the dashboard, and back; on a Mac or an iPad the one VoiceOver leaves alone. */
const FOCUS_COMBO = isApplePlatform() ? "Ctrl + Cmd + Shift + M" : "Ctrl + Alt + Shift + M";

const shortcuts = [
	{ label: t('sections.shortcuts.fullscreen'), combo: "Ctrl + Shift + F" },
	{ label: t('sections.shortcuts.gamingMode'), combo: "Ctrl + Shift + X" },
	{ label: t('sections.shortcuts.openMenu'), combo: "Ctrl + Shift + M" },
	{ label: t('sections.shortcuts.focusDashboard'), combo: FOCUS_COMBO },
	{ label: t('sections.shortcuts.toggleGamepad'), combo: "Ctrl + Shift + G" },
	{ label: t('sections.shortcuts.pointerLock'), combo: `Ctrl + Shift + ${t('sections.shortcuts.leftClick')}` },
];

/** The link to the paper to cite, for the foot of a layout. */
export function CiteLink({ className }: { className?: string }) {
	return (
		<a className={`cite-link text-xs font-semibold text-(--primary-text) underline underline-offset-2 ${className ?? ""}`}
			target="_blank" rel="noopener noreferrer" href="https://docs.selkies.io/citation/">
			{t('sections.shortcuts.citeNotice')}{" ↗"}
		</a>
	);
}

/**
 * "Powered by Selkies", the name linking to the project, where `ui_title` or
 * `ui_app_name` names the deployment other than "Selkies"; nothing otherwise.
 */
export function PoweredBy() {
	const d = useDashboard();
	const renamed = [d.uiTitle, d.serverSettings?.ui_app_name?.value].some((name) => {
		const text = String(name ?? "").trim();
		return text !== "" && text !== "Selkies";
	});
	if (!renamed) return null;
	const [before, after = ""] = t('poweredBy').split("{name}");
	return (
		<div className="powered-by text-xs text-muted-foreground">
			{before}<a className="font-semibold text-(--primary-text) underline underline-offset-2" target="_blank" rel="noopener noreferrer" href={PROJECT_URL}>Selkies</a>{after}
		</div>
	);
}

/** Whether the chords act here: the server's word where it locks it, else the stored pick, else the server's default. */
function shortcutsOn(): boolean {
	const server = getLastServerSettings()?.keyboard_shortcuts;
	if (server?.locked) return !!server.value;
	const saved = localStorage.getItem(getPrefixedKey("keyboard_shortcuts"));
	return saved !== null ? saved === 'true' : (server ? !!server.value : true);
}

/**
 * What a screen reader says with the stream, which takes every key, Tab with
 * them: the chord that leads to the dashboard. The core points its input
 * element at this id (`nameStream`). Nothing while the chords are the
 * session's; and not for a viewer without input, whose stream takes no key, so
 * no chord either, and which Tab leaves.
 */
export function StreamHelp() {
	const [enabled, setEnabled] = useState(shortcutsOn);
	useEffect(() => onCoreMessage((message) => {
		if (message.type === 'serverSettings' || message.type === 'settings') setEnabled(shortcutsOn());
	}), []);
	return enabled ? <p id="selkies-stream-help" hidden>{`${FOCUS_COMBO}: ${t('sections.shortcuts.focusDashboard')}`}</p> : null;
}

/** Renders the switch and the shortcut list. */
export function ShortcutsMenu() {
	const renderableSettings = computeRenderableSettings(getLastServerSettings());
	const [enabled, setEnabled] = useState(shortcutsOn);
	const toggle = () => {
		const value = !enabled;
		setEnabled(value);
		storeItem(getPrefixedKey("keyboard_shortcuts"), String(value));
		window.postMessage({ type: 'settings', settings: { keyboard_shortcuts: value } },
			window.location.origin);
	};
	return (
		<div className="shortcuts flex w-full flex-col gap-(--stack-gap) p-2">
			{(renderableSettings.keyboardShortcuts ?? true) && (
				<SwitchRow id="keyboardShortcutsToggle" label={t('sections.shortcuts.enabledLabel')} title={t('sections.shortcuts.enabledDetails')}
					checked={enabled} onToggle={toggle} />
			)}
			{shortcuts.map((s, i) => (
				<div key={i} className="shortcut-item flex items-center justify-between gap-3">
					<span className="text-sm text-foreground">{s.label}</span>
					<KbdGroup>
						{s.combo.split(' + ').map((key, j) => (
							<Fragment key={key}>
								{j > 0 && <span className="text-xs text-muted-foreground">+</span>}
								<Kbd>{key}</Kbd>
							</Fragment>
						))}
					</KbdGroup>
				</div>
			))}
		</div>
	);
};

export default ShortcutsMenu;