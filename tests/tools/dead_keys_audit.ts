/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Dead keys as Linux browsers report them. The events are those Chrome 159 and
 * Firefox 162 gave for key presses made on an X server with the German layout,
 * directly and through a nested Wayland compositor, and each sequence has to
 * leave the session with the text a plain field of that browser holds, nothing
 * held, and nothing typed twice.
 *
 * A dead key reaches the page in one of two ways. Where the toolkit shows the
 * accent it composes: a composition carries the accent and then the letter.
 * Where it does not, the keydown is `Dead`, the next one names the bare letter
 * or nothing at all, and the accented letter is in the keypress alone. That is
 * Chrome with the overlay read-only (`keyboard_keys_only`), with an IBus that
 * runs no engine, and with Xlib's own compose.
 *
 * Firefox composes nothing in a read-only field and never says which accent a
 * dead key was, so keys only there turns its input method off by style and
 * leaves the field editable, which is checked here too.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { bare, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [dead-keys] ${label}  ${String(detail)}`);
}

/**
 * One recording for each sequence, its events apart by spaces. A key event is
 * `+` (keydown), `=` (keypress) or `-` (keyup), then `key:code:keyCode:` and
 * its flags: S Shift, C Control, L Caps Lock, c composing, r repeat. `<` starts
 * a composition, `~` updates it, `>` ends it, and `!` is a textInput, each
 * followed by its text.
 */
const RECORDED: Record<string, Record<string, string>> = {
    "Chrome on X11, keys only": {
        "^ e": '+Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:187:S +e:KeyE:69: =è:KeyE:232: !è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:192: +Shift:ShiftLeft:16:S +E:KeyE:69:S =Ê:KeyE:202:S !Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Dead:Backquote:192:L +E:KeyE:69:L =Ê:KeyE:202:L !Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Dead:Backquote:192: +Dead:Backquote:192: =^:Backquote:94: !^ -Dead:Backquote:192:',
        "^ x": '+Dead:Backquote:192: +x:KeyX:88: =^:KeyX:94: !^ =x:KeyX:120: !x -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:192: +Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:192: +ArrowLeft:ArrowLeft:37: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on Wayland, keys only": {
        "^ e": '+Dead:Backquote:192: -Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:187:S -Dead:Equal:187:S -Shift:ShiftLeft:16: +e:KeyE:69: =è:KeyE:232: !è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:192: -Dead:Backquote:192: +Shift:ShiftLeft:16:S +E:KeyE:69:S =Ê:KeyE:202:S !Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Dead:Backquote:192:L -Dead:Backquote:192:L +E:KeyE:69:L =Ê:KeyE:202:L !Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Dead:Backquote:192: -Dead:Backquote:192: +Dead:Backquote:192: =^:Backquote:94: !^ -Dead:Backquote:192:',
        "^ x": '+Dead:Backquote:192: -Dead:Backquote:192: +x:KeyX:88: -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:192: -Dead:Backquote:192: +Backspace:Backspace:8: -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:192: -Dead:Backquote:192: +ArrowLeft:ArrowLeft:37: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:192: -Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on X11, IBus with no engine": {
        "^ e": '+Dead:Backquote:192: -Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:187:S -Dead:Equal:187:S +e:KeyE:69: =è:KeyE:232: !è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:192: -Dead:Backquote:192: +E:KeyE:69:S =Ê:KeyE:202:S !Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Dead:Backquote:192:L -Dead:Backquote:192:L +E:KeyE:69:L =Ê:KeyE:202:L !Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Dead:Backquote:192: -Dead:Backquote:192: +Dead:Backquote:192: =^:Backquote:94: !^ -Dead:Backquote:192:',
        "^ x": '+Dead:Backquote:192: -Dead:Backquote:192: +Process:KeyX:229: !^x -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:192: -Dead:Backquote:192: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:192: -Dead:Backquote:192: +ArrowLeft:ArrowLeft:37: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:192: -Dead:Backquote:192: +e:KeyE:69: =ê:KeyE:234: !ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on X11, Xlib's compose": {
        "^ e": '+Dead:Backquote:192: -Dead:Backquote:192: +Null::0: =ê::234: !ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:187:S -Dead:Equal:187:S -Shift:ShiftLeft:16: +Null::0: =è::232: !è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:192: -Dead:Backquote:192: +Shift:ShiftLeft:16:S +Null::0:S =Ê::202:S !Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Dead:Backquote:192:L -Dead:Backquote:192:L +Null::0:L =Ê::202:L !Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Dead:Backquote:192: -Dead:Backquote:192: +Dead:Backquote:192: +Null::0: =^::94: !^ -Dead:Backquote:192:',
        "^ x": '+Dead:Backquote:192: -Dead:Backquote:192: -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:192: -Dead:Backquote:192: -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:192: -Dead:Backquote:192: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:192: -Dead:Backquote:192: +Null::0: =ê::234: !ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on X11": {
        "^ e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Process:Equal:229:S < ~` -Dead:Equal:187:Sc +Process:KeyE:229:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Process:Backquote:229:L < ~^ -Dead:Backquote:192:Lc +Process:KeyE:229:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backquote:229:c ~^ !^ >^ -Dead:Backquote:192:',
        "^ x": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyX:229:c ~^x !^x >^x -x:KeyX:88:',
        "^ BackSpace a": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backspace:229:c ~ ! > +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:ArrowLeft:229:c ~^ !^ >^ -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on Wayland": {
        "^ e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Process:Equal:229:S < ~` -Dead:Equal:187:Sc -Shift:ShiftLeft:16:c +Process:KeyE:229:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Shift:ShiftLeft:16:Sc +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Process:Backquote:229:L < ~^ -Dead:Backquote:192:Lc +Process:KeyE:229:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backquote:229:c ~^ !^ >^ -Dead:Backquote:192:',
        "^ x": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyX:229:c ~ ! > -x:KeyX:88:',
        "^ BackSpace a": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backspace:229:c ~ ! > -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:ArrowLeft:229:c ~ ! > -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Process:Backquote:229:C < ~^ -Dead:Backquote:192:Cc -Control:ControlLeft:17:c',
        "^ e, held": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on X11, IBus": {
        "^ e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Process:Equal:229:S < ~` -Dead:Equal:187:Sc -Shift:ShiftLeft:16:c +Process:KeyE:229:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Shift:ShiftLeft:16:Sc +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Process:Backquote:229:L < ~^ -Dead:Backquote:192:Lc +Process:KeyE:229:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backquote:229:c ~^ !^ >^ -Dead:Backquote:192:',
        "^ x": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c -x:KeyX:88:c',
        "^ BackSpace a": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backspace:229:c ~ ! > -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c -ArrowLeft:ArrowLeft:37:c +Process:KeyE:229:c ~ê !ê >ê -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê +e:KeyE:69:r =e:KeyE:101:r !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Chrome on X11, Fcitx": {
        "^ e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Process:Equal:229:S < ~` -Dead:Equal:187:Sc -Shift:ShiftLeft:16:c +Process:KeyE:229:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Shift:ShiftLeft:16:Sc +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20: -CapsLock:CapsLock:20:L +Process:Backquote:229:L < ~^ -Dead:Backquote:192:Lc +Process:KeyE:229:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L',
        "^ ^": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backquote:229:c ~^ !^ >^ -Dead:Backquote:192:',
        "^ x": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyX:229:c ~^ !^ >^ +x:KeyX:88: =x:KeyX:120: !x -x:KeyX:88:',
        "^ BackSpace a": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:Backspace:229:c ~ ! > -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:ArrowLeft:229:c ~^ !^ >^ +ArrowLeft:ArrowLeft:37: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:192:C -Dead:Backquote:192:C -Control:ControlLeft:17:',
        "^ e, held": '+Process:Backquote:229: < ~^ -Dead:Backquote:192:c +Process:KeyE:229:c ~ê !ê >ê +e:KeyE:69: =e:KeyE:101: !e +e:KeyE:69:r =e:KeyE:101:r !e -e:KeyE:69:',
    },
    "Firefox on X11": {
        "^ e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:0:S < ~` -Dead:Equal:0:Sc -Shift:ShiftLeft:16:c +e:KeyE:69:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Shift:ShiftLeft:16:Sc +E:KeyE:69:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L +Dead:Backquote:0:L < ~^ -Dead:Backquote:0:Lc +E:KeyE:69:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:',
        "^ ^": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Dead:Backquote:0:c !^ >^ -Dead:Backquote:0:',
        "^ x": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +x:KeyX:88:c ~^x !^x >^x -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Backspace:Backspace:8:c ~ ! > -Process:Backspace:229: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +ArrowLeft:ArrowLeft:37:c !^ >^ -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:0:C -Dead:Backquote:0:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê +e:KeyE:69: =e:KeyE:101: !e +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
    },
    "Firefox on X11, IBus": {
        "^ e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:0:S < ~` -Dead:Equal:0:Sc -Shift:ShiftLeft:16:c +e:KeyE:69:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Shift:ShiftLeft:16:Sc +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L +Dead:Backquote:0:L < ~^ -Dead:Backquote:0:Lc +E:KeyE:69:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:',
        "^ ^": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Dead:Backquote:0:c !^ >^ -Dead:Backquote:0:',
        "^ x": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +x:KeyX:88:c -x:KeyX:88:c',
        "^ BackSpace a": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Backspace:Backspace:8:c ~ ! > -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +ArrowLeft:ArrowLeft:37:c -ArrowLeft:ArrowLeft:37:c +e:KeyE:69:c ~ê !ê >ê -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:0:C -Dead:Backquote:0:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê +e:KeyE:69: =e:KeyE:101: !e +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
    },
    "Firefox on X11, Fcitx": {
        "^ e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê -e:KeyE:69:',
        "` e": '+Shift:ShiftLeft:16:S +Dead:Equal:0:S < ~` -Dead:Equal:0:Sc -Shift:ShiftLeft:16:c +e:KeyE:69:c ~è !è >è -e:KeyE:69:',
        "^ E": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Shift:ShiftLeft:16:Sc +Process:KeyE:229:Sc ~Ê !Ê >Ê -E:KeyE:69:S -Shift:ShiftLeft:16:',
        "Caps Lock, ^ e": '+CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:L +Dead:Backquote:0:L < ~^ -Dead:Backquote:0:Lc +E:KeyE:69:Lc ~Ê !Ê >Ê -E:KeyE:69:L +CapsLock:CapsLock:20:L -CapsLock:CapsLock:20:',
        "^ ^": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Dead:Backquote:0:c !^ >^ -Dead:Backquote:0:',
        "^ x": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +x:KeyX:88:c !^ >^ +x:KeyX:88: =x:KeyX:120: !x -x:KeyX:88:',
        "^ BackSpace a": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +Backspace:Backspace:8:c ~ > -Backspace:Backspace:8: +a:KeyA:65: =a:KeyA:97: !a -a:KeyA:65:',
        "^ Left e": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +ArrowLeft:ArrowLeft:37:c !^ >^ +ArrowLeft:ArrowLeft:37: -ArrowLeft:ArrowLeft:37: +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
        "Ctrl+^": '+Control:ControlLeft:17:C +Dead:Backquote:0:C -Dead:Backquote:0:C -Control:ControlLeft:17:',
        "^ e, held": '+Dead:Backquote:0: < ~^ -Dead:Backquote:0:c +e:KeyE:69:c ~ê !ê >ê +e:KeyE:69: =e:KeyE:101: !e +e:KeyE:69: =e:KeyE:101: !e -e:KeyE:69:',
    },
};

/** The text each sequence leaves after the `b` typed before it. */
const WRITES: Record<string, string> = {
    '^ e': 'bê', '` e': 'bè', '^ E': 'bÊ', 'Caps Lock, ^ e': 'bÊ', '^ ^': 'b^', '^ x': 'b^x', '^ BackSpace a': 'ba',
    '^ Left e': 'b^←e', 'Ctrl+^': 'bCtrl+^', '^ e, held': 'bêe',
};

/** Where the browser itself, or its input method, makes something else of a sequence. */
const EXCEPT: Record<string, Record<string, string>> = {
    // Blink's own composer drops the accent at the arrow.
    'Chrome on X11, keys only': { '^ Left e': 'b←e' },
    // It writes nothing for the pair on Wayland; the page types the key's own character.
    'Chrome on Wayland, keys only': { '^ Left e': 'b←e', '^ x': 'bx' },
    'Chrome on X11, IBus with no engine': { '^ Left e': 'b←e' },
    // Xlib takes the key that ends a compose for itself.
    "Chrome on X11, Xlib's compose": { '^ Left e': 'be', '^ x': 'b' },
    // The arrow goes to the toolkit, which writes the accent for it.
    'Chrome on X11': { '^ Left e': 'b^e' },
    'Chrome on Wayland': { '^ Left e': 'be', '^ x': 'b' },
    'Chrome on X11, IBus': { '^ Left e': 'bê', '^ x': 'b^' },
    'Firefox on X11': { '^ Left e': 'b^e' },
    'Firefox on X11, IBus': { '^ Left e': 'bê', '^ x': 'b^' },
};

const BLINK = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36';
const GECKO = 'Mozilla/5.0 (X11; Linux x86_64; rv:162.0) Gecko/20100101 Firefox/162.0';

/** Makes the globals those of a Linux browser; Chrome alone names the layout's keys. */
function setPlatform(blink: boolean): void {
    const keyboard = { getLayoutMap: (): Promise<Map<string, string>> => Promise.resolve(new Map([['Backquote', '^']])) };
    Object.defineProperty(globalThis, 'navigator', {
        value: { platform: 'Linux x86_64', userAgent: blink ? BLINK : GECKO,
                 ...(blink ? { userAgentData: { brands: [{ brand: 'Google Chrome' }] }, keyboard } : {}) },
        configurable: true, writable: true });
    Object.assign(globalThis, { window: globalThis, TextEvent: class {}, chrome: blink ? { runtime: {} } : undefined });
}

type AuditedInput = Input & { sent: string[] };

/** An `Input` with only what the key and composition handlers touch. */
async function makeInput(): Promise<AuditedInput> {
    const input = bare<AuditedInput>(Input);
    input.sent = [];
    input.send = (msg: string) => input.sent.push(msg);
    input._keyDownList = {};
    input._momentaryChordMods = new Set();
    input._altKeysymByCode = new Map();
    input._newestKey = null;
    input._keyRepeat = { writing: false, other: false, delay: null, interval: null };
    input._altGrArmed = false;
    input.isComposing = false;
    input.compositionString = '';
    input._lastTextInputCommit = null;
    input._pendingChord = null;
    input._chordKeySent = false;
    input._afterDeadKey = false;
    input._writingKey = null;
    input._layoutKeys = null;
    input._EVENT_MARKER = '_GUAC_KEYBOARD_HANDLED_BY_0';
    input._startKeyHeartbeat = () => {};
    input._stopKeyHeartbeat = () => {};
    input._clearCompositionHostSoon = () => {};
    input._readLayoutKeys();
    await new Promise((resolve) => { setTimeout(resolve, 0); });
    return input;
}

const KEY_EVENT = /^([+=-])(.+?):(\w*):(\d+):(\w*)$/;
const NAMED: Record<string, string> = { Null: '\0', Space: ' ' };

/** Plays a recording through the handlers, after a `b`, and returns the wire. */
async function play(recording: string, readOnly: boolean): Promise<string[]> {
    const input = await makeInput();
    const target = standIn<HTMLInputElement>({ tagName: 'INPUT', readOnly, classList: { contains: () => false }, parentElement: null });
    // Whether the last keydown, and the last key event of either kind, was canceled.
    let keydownStopped = false;
    let stopped = false;
    for (const [i, token] of `+b:KeyB:66: =b:KeyB:98: !b -b:KeyB:66: ${recording}`.split(' ').entries()) {
        const base = { target, isTrusted: true, timeStamp: i, preventDefault() { stopped = true; }, stopPropagation() {} };
        const at = KEY_EVENT.exec(token);
        if (at) {
            const [, kind, key, code, keyCode, flags] = at;
            // No keypress follows a canceled keydown.
            if (kind === '=' && keydownStopped) continue;
            if (kind !== '-') stopped = false;
            const on: Record<string, boolean> = { Shift: flags.includes('S'), Control: flags.includes('C'), CapsLock: flags.includes('L') };
            const event = standIn<KeyboardEvent>({ ...base, type: { '+': 'keydown', '=': 'keypress' }[kind] ?? 'keyup',
                key: NAMED[key] ?? key, code, keyCode: Number(keyCode), location: /Left$/.test(code) && !code.startsWith('Arrow') ? 1 : 0,
                isComposing: flags.includes('c'), repeat: flags.includes('r'), shiftKey: on.Shift, ctrlKey: on.Control, altKey: false, metaKey: false,
                getModifierState: (name: string) => on[name] ?? false });
            if (kind === '+') {
                input._handleKeyDown(event);
                keydownStopped = stopped;
            }
            if (kind === '=') input._handleKeyPress(event);
            if (kind === '-') input._handleKeyUp(event);
            continue;
        }
        const data = token.slice(1);
        const composition = standIn<CompositionEvent>({ ...base, type: 'composition', data });
        if (token.startsWith('<')) input._compositionStart(composition);
        else if (token.startsWith('~')) input._compositionUpdate(composition);
        else if (token.startsWith('>')) input._compositionEnd(composition);
        // A canceled key or keypress writes nothing, while a commit is no key's own.
        else if (input.isComposing || !stopped) input._handleTextInput(standIn<InputEvent>({ ...base, type: 'textInput', data }));
    }
    clearTimeout(input._momentaryChordModsTimer);
    return input.sent;
}

const CONTROL = 0xffe3;
const BACKSPACE = 0xff08;
const LEFT = 0xff51;

/** The text a wire of presses leaves, a BackSpace taking back the last, and the keys it leaves down. */
function read(sent: string[]): { text: string; held: string[] } {
    const text: string[] = [];
    const down = new Set<number>();
    for (const message of sent) {
        const [verb, value] = message.split(',');
        const keysym = Number(value);
        if (verb === 'ku') down.delete(keysym);
        if (verb !== 'kd') continue;
        down.add(keysym);
        const char = keysym === LEFT ? '←' : keysym >= 0x01000000 ? String.fromCodePoint(keysym - 0x01000000) : String.fromCodePoint(keysym);
        if (keysym === BACKSPACE) text.pop();
        else if (keysym < 0xff00 || keysym > 0xffff || keysym === LEFT) text.push(down.has(CONTROL) ? `Ctrl+${char}` : char);
    }
    return { text: text.join(''), held: [...down].map((k) => `0x${k.toString(16)}`) };
}

for (const [browser, sequences] of Object.entries(RECORDED)) {
    const blink = browser.startsWith('Chrome');
    setPlatform(blink);
    for (const [name, recording] of Object.entries(sequences)) {
        const sent = await play(recording, browser.endsWith('keys only'));
        const { text, held } = read(sent);
        // Firefox does not say which key it was, and another key would be another shortcut.
        const wanted = EXCEPT[browser]?.[name] ?? (name === 'Ctrl+^' && !blink ? 'b' : WRITES[name]);
        const same = name.endsWith('held') ? /^bêe+$/.test(text) : text === wanted;
        check(`${browser}: ${name} types ${wanted.slice(1) || 'nothing'}`, same && held.length === 0,
              `${JSON.stringify(text)}${held.length ? `, holding ${held.join(' ')}` : ''} from ${sent.join(' ')}`);
    }
}

// Keys only: Chrome's overlay goes read-only, Firefox's keeps composing dead keys with its input method off.
for (const [blink, readonly, style] of [[true, true, ''], [false, false, 'disabled']] as const) {
    setPlatform(blink);
    const attributes = new Set<string>();
    const styles: Record<string, string> = {};
    const input = bare<Input>(Input);
    input.element = standIn<HTMLElement>({
        toggleAttribute(name: string, force?: boolean): boolean { if (force) attributes.add(name); else attributes.delete(name); return !!force; },
        style: { setProperty(name: string, value: string | null): void { styles[name] = value ?? ''; } },
    });
    const before = Input.keysOnly;
    Input.keysOnly = true;
    input._applyKeysOnly();
    check(`keys only in ${blink ? 'Chrome is a read-only field' : 'Firefox is a field with no input method'}`,
          attributes.has('readonly') === readonly && (styles['ime-mode'] ?? '') === style, `${[...attributes].join(' ')} ${JSON.stringify(styles)}`);
    Input.keysOnly = false;
    input._applyKeysOnly();
    check(`and off it is a plain field again in ${blink ? 'Chrome' : 'Firefox'}`, !attributes.has('readonly') && styles['ime-mode'] !== 'disabled', JSON.stringify(styles));
    Input.keysOnly = before;
}

process.exit(failed === 0 ? 0 : 1);
