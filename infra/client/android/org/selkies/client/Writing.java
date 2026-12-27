/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

package org.selkies.client;

import android.app.Activity;
import android.content.Context;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

/**
 * What the keyboard on the screen writes in. A keyboard composes text, as Korean, Japanese, and
 * every suggestion need, only for a view with an input connection, which NativeActivity has none
 * of. The view shows nothing; what is written goes to crates/selkies-app/src/writing.rs, which
 * calls this class and gives it its native method.
 */
public final class Writing extends View {
    /** Text the keyboard is still composing, in place of what it composed before. */
    private static final int COMPOSING = 0;
    /** Finished text, in place of what was being composed. */
    private static final int TEXT = 1;

    private final InputMethodManager keyboards;
    private boolean secret;
    private String unfinished = "";

    private Writing(Context context) {
        super(context);
        keyboards = (InputMethodManager) context.getSystemService(Context.INPUT_METHOD_SERVICE);
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    private static native void wrote(int what, String text);

    private static native void erased(int before, int after);

    /** Shows the keyboard, for a password if it is secret, or hides it. On the thread of the views. */
    public static void show(Activity activity, boolean shown, boolean secret) {
        ViewGroup content = activity.findViewById(android.R.id.content);
        Writing view = content.findViewWithTag(Writing.class);
        if (view == null) {
            if (!shown) {
                return;
            }
            view = new Writing(activity);
            view.setTag(Writing.class);
            content.addView(view, new ViewGroup.LayoutParams(1, 1));
        }
        if (!shown) {
            view.keyboards.hideSoftInputFromWindow(view.getWindowToken(), 0);
            view.clearFocus();
            return;
        }
        view.requestFocus();
        if (view.secret != secret) {
            view.secret = secret;
            view.keyboards.restartInput(view);
        }
        view.keyboards.showSoftInput(view, 0);
    }

    @Override
    public boolean onCheckIsTextEditor() {
        return true;
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo editor) {
        editor.inputType = InputType.TYPE_CLASS_TEXT
                | (secret ? InputType.TYPE_TEXT_VARIATION_PASSWORD : InputType.TYPE_TEXT_VARIATION_NORMAL);
        // What is typed into a session is nothing for the keyboard to learn from
        editor.imeOptions = EditorInfo.IME_ACTION_NONE | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
        unfinished = "";
        return new Connection(this);
    }

    /**
     * Hands on what is written and keeps none of it: the keyboard finds no text around the caret, so
     * it takes up no word again that the session has already.
     */
    private static final class Connection extends BaseInputConnection {
        private final Writing view;

        Connection(Writing view) {
            super(view, false);
            this.view = view;
        }

        @Override
        public boolean setComposingText(CharSequence text, int caret) {
            view.unfinished = text.toString();
            wrote(COMPOSING, view.unfinished);
            return true;
        }

        @Override
        public boolean commitText(CharSequence text, int caret) {
            view.unfinished = "";
            if ("\n".contentEquals(text)) {
                wrote(COMPOSING, "");
                return key(KeyEvent.KEYCODE_ENTER);
            }
            wrote(TEXT, text.toString());
            return true;
        }

        @Override
        public boolean finishComposingText() {
            if (!view.unfinished.isEmpty()) {
                wrote(TEXT, view.unfinished);
                view.unfinished = "";
            }
            return true;
        }

        @Override
        public boolean setComposingRegion(int start, int end) {
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            erased(before, after);
            return true;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int before, int after) {
            erased(before, after);
            return true;
        }

        @Override
        public boolean performEditorAction(int action) {
            return key(KeyEvent.KEYCODE_ENTER);
        }

        /** A key goes the way of a keyboard's that is attached. */
        private boolean key(int code) {
            return sendKeyEvent(new KeyEvent(KeyEvent.ACTION_DOWN, code))
                    && sendKeyEvent(new KeyEvent(KeyEvent.ACTION_UP, code));
        }
    }
}
