/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import { useState, useEffect, useRef, type RefObject } from "react";
import { Textarea } from "@/components/ui/textarea";
import { Label } from "@/components/ui/label";
import { ActionButton, SwitchRow, Clip } from "@/panels/controls";
import { computeRenderableSettings, getLastClipboardContent, getLastServerSettings, getPrefixedKey, onCoreMessage, serverSettingsOf, storedBool, type ServerSetting, storeItem } from "@/utils";
import { t } from "@/i18n";

/**
 * The clipboard view of the overflow menu: the server clipboard's text,
 * editable, plus an image upload when the binary clipboard is on.
 *
 * Reads `clipboardContentUpdate` and `serverSettings` messages from the core
 * and posts `clipboardUpdateFromUI` (text the user edited, on leaving the box),
 * `clipboardImageUpdate` (an image blob), `clipboardCopySecret` (the masked
 * secret's copy button), and `settings` (the `enable_binary_clipboard` toggle,
 * which the core persists). A
 * rejected non-image file is reported through the `fileUpload` warning channel
 * core-emitted clipboard skips use.
 *
 * The image picker belongs to the page, not to the view: the view unmounts the
 * moment its menu closes, and a picker unmounted with it never reports the
 * pick; the page outlives every menu.
 * @module
 */

/** The page's image picker, created on first use and kept for the page's life. */
let imagePicker: HTMLInputElement | null = null;
/** The image picked last, shown again when the view mounts. */
let lastPickedImage: File | null = null;

/**
 * Opens the browser's file dialog for an image and hands the pick to
 * `onPicked`, whether or not the view that asked is still mounted.
 * @param onPicked Receives the chosen file.
 */
function pickClipboardImage(onPicked: (file: File) => void): void {
	if (!imagePicker) {
		imagePicker = document.createElement('input');
		imagePicker.type = 'file';
		imagePicker.accept = 'image/*';
		imagePicker.style.display = 'none';
		document.body.appendChild(imagePicker);
	}
	const picker = imagePicker;
	picker.onchange = () => {
		const file = picker.files?.[0];
		// Cleared so re-picking the same file fires a change event.
		picker.value = '';
		if (file) onPicked(file);
	};
	picker.click();
}

/**
 * Renders the clipboard text area, the binary-clipboard switch, and the image
 * upload controls.
 *
 * State is seeded from the cached `clipboardContentUpdate`: the panel mounts
 * when its submenu opens, usually long after the core last reported the
 * clipboard. Large server clipboards arrive as a bounded, truncated preview;
 * editing it would echo the cut-down text back over the real server
 * clipboard on blur, so truncated content renders read-only. Text the
 * session's owner marked secret arrives as that flag alone and renders masked
 * and read-only, with a button that has the core copy it to this device.
 */
/** Tallest the preview is shown, matching the max-h-32 the canvas carries. */
const PREVIEW_MAX_PX = 128;
/** What the clipboard box shows for a secret, which the core never hands over. */
const CLIPBOARD_SECRET_MASK = '\u2022'.repeat(8);

/** Posts what the user typed in the box, once. */
function sendTyped(typed: RefObject<string | null>): void {
	if (typed.current === null) return;
	window.postMessage({ type: 'clipboardUpdateFromUI', text: typed.current }, window.location.origin);
	typed.current = null;
}

/** A switch's state: a locked server value, else the stored preference, else
 * the server's value. A direction switch's server value is the deployment's
 * default for it (`clipboard_send`, `clipboard_receive`). */
const resolvedBool = (key: string, server: ServerSetting | undefined) =>
	server?.locked ? server.value === true : storedBool(key, server ? server.value === true : true);

export function Clipboard() {
	const [dashboardClipboardContent, setDashboardClipboardContent] = useState(
		() => getLastClipboardContent()?.text ?? '');
	const [clipboardTruncated, setClipboardTruncated] = useState(
		() => getLastClipboardContent()?.truncated ?? false);
	const [clipboardSecret, setClipboardSecret] = useState(
		() => getLastClipboardContent()?.secret ?? false);
	const [clipboardImage, setClipboardImage] = useState<File | null>(() => lastPickedImage);
	const previewRef = useRef<HTMLCanvasElement>(null);
	const [renderableSettings, setRenderableSettings] = useState(() => computeRenderableSettings(getLastServerSettings()));
	/** A switch's starting state; the panel mounts when it opens, after the
	 * server settings arrived. */
	const startingBool = (key: string, serverKey = key) => resolvedBool(key, getLastServerSettings()?.[serverKey]);
	const [enableBinaryClipboard, setEnableBinaryClipboard] = useState(() => startingBool("enable_binary_clipboard"));
	const [clipboardUp, setClipboardUp] = useState(() => startingBool("clipboard_in_enabled", "clipboard_send"));
	const [clipboardDown, setClipboardDown] = useState(() => startingBool("clipboard_out_enabled", "clipboard_receive"));
	const [clipboardSeamless, setClipboardSeamless] = useState(() => startingBool("clipboard_seamless"));

	/** One clipboard switch: optimistic, stored, then posted like any setting. */
	const toggleClientSetting = (key: string, value: boolean,
		setValue: (v: boolean) => void) => {
		setValue(value);
		storeItem(getPrefixedKey(key), String(value));
		window.postMessage({ type: 'settings', settings: { [key]: value } }, window.location.origin);
	};

	const handleBinaryClipboardToggle = () => {
		const newState = !enableBinaryClipboard;
		setEnableBinaryClipboard(newState);
		window.postMessage(
			{ type: 'settings', settings: { enable_binary_clipboard: newState } },
			window.location.origin
		);
	};

	/**
	 * What the user typed in the box since it was last posted, null for nothing.
	 * The box can show text older than the session's clipboard, which a copy
	 * made on this computer does not update, and one left as it was posts
	 * nothing; nor does one whose text a session copy replaced.
	 */
	const typed = useRef<string | null>(null);
	// A menu that shuts takes the box away without a blur.
	useEffect(() => () => sendTyped(typed), []);

	useEffect(() => onCoreMessage((message) => {
		if (message.type === 'clipboardContentUpdate') {
			if (typeof message.text === 'string') {
				typed.current = null;
				setDashboardClipboardContent(message.text);
				setClipboardTruncated(message.truncated === true);
				setClipboardSecret(message.secret === true);
			}
		}

		if (message.type === 'serverSettings') {
			const payload = serverSettingsOf(message.payload);
			setRenderableSettings(computeRenderableSettings(payload));
			const follow = (key: string, server: ServerSetting | undefined, set: (v: boolean) => void) => {
				if (server) set(resolvedBool(key, server));
			};
			follow('enable_binary_clipboard', payload?.enable_binary_clipboard, setEnableBinaryClipboard);
			follow('clipboard_seamless', payload?.clipboard_seamless, setClipboardSeamless);
			follow('clipboard_in_enabled', payload?.clipboard_send, setClipboardUp);
			follow('clipboard_out_enabled', payload?.clipboard_receive, setClipboardDown);
		}
	}), []);

	const handleClipboardChange = (event: React.ChangeEvent<HTMLTextAreaElement>) => {
		typed.current = event.target.value;
		setDashboardClipboardContent(event.target.value);
	};

	/** Has the core write the masked secret to this device's clipboard, inside this click. */
	const handleCopySecret = () => {
		window.postMessage({ type: 'clipboardCopySecret' }, window.location.origin);
	};

	/** Sends a picked image to the session clipboard, or reports a non-image. */
	const handleImagePicked = (file: File) => {
		if (!file.type.startsWith('image/')) {
			window.postMessage({
				type: 'fileUpload',
				payload: {
					status: 'warning',
					fileName: 'clipboard-image',
					message: t('notifications.clipboardImageRejected', {
						name: file.name,
						mime: file.type || 'unknown',
					}),
				},
			}, window.location.origin);
			return;
		}
		lastPickedImage = file;
		setClipboardImage(file);
		window.postMessage({
			type: 'clipboardImageUpdate',
			imageBlob: file,
		}, window.location.origin);
	};

	// The preview draws the picked image rather than pointing an <img> at a URL
	// for it: decoding the bytes that were picked is the whole of it, so there
	// is no URL to mint, hand to the DOM, scheme-check, or revoke.
	useEffect(() => {
		const canvas = previewRef.current;
		if (!canvas || !clipboardImage) return;
		let canceled = false;
		createImageBitmap(clipboardImage).then(bitmap => {
			if (canceled) {
				bitmap.close();
				return;
			}
			// The panel shows it at most PREVIEW_MAX_PX tall; drawing it that
			// size keeps a multi-megapixel picture off the canvas as well.
			const scale = Math.min(1, PREVIEW_MAX_PX / bitmap.height);
			canvas.width = Math.max(1, Math.round(bitmap.width * scale));
			canvas.height = Math.max(1, Math.round(bitmap.height * scale));
			canvas.getContext('2d')?.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
			bitmap.close();
		}).catch(() => {});
		return () => { canceled = true; };
	}, [clipboardImage]);

	const handleImageButtonClick = () => {
		pickClipboardImage(handleImagePicked);
	};

	const handleClearImage = () => {
		lastPickedImage = null;
		setClipboardImage(null);
	};

	return (
		<div className="flex w-full flex-col gap-(--stack-gap) p-2">
			{(renderableSettings.clipboardUp ?? true) && (
				<SwitchRow id="clipboardUpToggle" label={t('sections.clipboard.upLabel')} title={t('sections.clipboard.upDetails')}
					checked={clipboardUp} onToggle={() => toggleClientSetting("clipboard_in_enabled", !clipboardUp, setClipboardUp)} />
			)}
			{(renderableSettings.clipboardDown ?? true) && (
				<SwitchRow id="clipboardDownToggle" label={t('sections.clipboard.downLabel')} title={t('sections.clipboard.downDetails')}
					checked={clipboardDown} onToggle={() => toggleClientSetting("clipboard_out_enabled", !clipboardDown, setClipboardDown)} />
			)}
			{(renderableSettings.clipboardSeamless ?? true) && (
				<SwitchRow id="clipboardSeamlessToggle" label={t('sections.clipboard.seamlessLabel')} title={t('sections.clipboard.seamlessDetails')}
					checked={clipboardSeamless} onToggle={() => toggleClientSetting("clipboard_seamless", !clipboardSeamless, setClipboardSeamless)} />
			)}
			{(renderableSettings.binaryClipboard ?? true) && (
				<SwitchRow id="enableBinaryClipboardToggle" label={t('sections.clipboard.binaryModeLabel')} title={t('sections.clipboard.binaryModeDetails')}
					checked={enableBinaryClipboard} onToggle={handleBinaryClipboardToggle} />
			)}

			<div className="flex flex-col gap-(--field-gap)">
			<Label htmlFor="dashboardClipboardTextarea" className="text-sm font-medium">{t('sections.clipboard.title')}</Label>
			<Textarea
				id="dashboardClipboardTextarea"
				value={clipboardSecret ? CLIPBOARD_SECRET_MASK : dashboardClipboardContent}
				onChange={handleClipboardChange}
				onBlur={() => sendTyped(typed)}
				readOnly={clipboardTruncated || clipboardSecret}
				rows={3}
				placeholder={t('clipboard.inputPlaceholder')}
				className="allow-native-input resize-none bg-background/95 overflow-y-auto max-h-[96px] text-sm"
			/>
			</div>

			{clipboardSecret && (
				<div className="flex flex-col gap-1.5">
					<p className="text-xs text-muted-foreground">{t('sections.clipboard.hiddenNotice')}</p>
					<ActionButton title={t('sections.clipboard.copyHidden')} onClick={handleCopySecret}>
						<Clip>{t('sections.clipboard.copyHidden')}</Clip>
					</ActionButton>
				</div>
			)}

			{/* Image writes need the binary clipboard: the server drops them otherwise. */}
			{(renderableSettings.binaryClipboard ?? true) && enableBinaryClipboard && (
			<div className="flex flex-col gap-2">
				{/* Clear goes on a line of its own under Upload when an image is held, rather than halving it. */}
				<div className="flex flex-col gap-2">
					<ActionButton onClick={handleImageButtonClick} className="w-full" title={t('clipboard.uploadImage')}>
						<Clip>{t('clipboard.uploadImage')}</Clip>
					</ActionButton>
					{clipboardImage && (
						<ActionButton onClick={handleClearImage} className="w-full" title={t('clipboard.clearImage')}>
							<Clip>{t('clipboard.clearImage')}</Clip>
						</ActionButton>
					)}
				</div>

				{clipboardImage && (
					<canvas
						ref={previewRef}
						role="img"
						aria-label={t('clipboard.previewAlt')}
						className="max-w-full max-h-24 rounded border"
					/>
				)}
			</div>
			)}
		</div>
	);
}
