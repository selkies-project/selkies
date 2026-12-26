/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

package org.selkies.client;

import android.app.Activity;
import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;

/**
 * Takes the links and the files that other programs open. NativeActivity hands on nothing of a link
 * that comes while it runs. This shows nothing, keeps what came for crates/selkies-app/src/opened.rs,
 * which fetches it, and brings the program to the screen. Any program may start it, so it does
 * nothing else: whether a link is followed is asked there.
 */
public final class Opened extends Activity {
    /** More than a file that names a session is long. */
    private static final int MOST = 64 * 1024;

    private static String last;

    /** What came last, once: a link, or the text of a file after a line's end. */
    public static synchronized String take() {
        String taken = last;
        last = null;
        return taken;
    }

    private static synchronized void keep(String came) {
        last = came;
    }

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        Uri link = getIntent().getData();
        if (link != null) {
            keep("content".equals(link.getScheme()) ? "\n" + read(link) : link.toString());
        }
        startActivity(new Intent(this, NativeActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        finish();
    }

    /** The text of a file, or nothing where it cannot be read or is too long. */
    private String read(Uri file) {
        try (InputStream in = getContentResolver().openInputStream(file)) {
            ByteArrayOutputStream text = new ByteArrayOutputStream();
            byte[] part = new byte[4096];
            for (int length; in != null && (length = in.read(part)) > 0; ) {
                text.write(part, 0, length);
                if (text.size() > MOST) {
                    return "";
                }
            }
            return new String(text.toByteArray(), StandardCharsets.UTF_8);
        } catch (IOException | RuntimeException refused) {
            return "";
        }
    }
}
