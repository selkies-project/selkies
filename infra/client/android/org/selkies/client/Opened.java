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
import android.os.Handler;
import android.os.Looper;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Takes the links and the files that other programs open. NativeActivity hands on nothing of a link
 * that comes while it runs. This shows nothing, keeps what came for crates/selkies-app/src/opened.rs,
 * which fetches it, and brings the program to the screen. Any program may start it, so it does
 * nothing else: whether a link is followed is asked there.
 *
 * <p>A file is read beside the program's own thread, which a running session needs, and may take a
 * few seconds: the program that hands it over may never answer. The leave to read ends with this
 * activity, which waits as long.
 */
public final class Opened extends Activity {
    /** More than a file that names a session is long. */
    private static final int MOST = 64 * 1024;

    /** How long a file may take, in milliseconds. */
    private static final long PATIENCE = 4000;
    /** How many readings that never ended are put up with. */
    private static final int STUCK = 4;
    private static final AtomicInteger READINGS = new AtomicInteger();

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
        if (link == null || !"content".equals(link.getScheme())) {
            hand(link == null ? null : link.toString());
            return;
        }
        if (READINGS.incrementAndGet() > STUCK) {
            READINGS.decrementAndGet();
            hand("\n");
            return;
        }
        Thread reading = new Thread(() -> {
            String text = "\n" + read(link);
            READINGS.decrementAndGet();
            runOnUiThread(() -> hand(text));
        }, "selkies-opened");
        reading.setDaemon(true);
        reading.start();
        new Handler(Looper.getMainLooper()).postDelayed(() -> hand("\n"), PATIENCE);
    }

    /** Keeps what came and brings the program to the screen, the first time it is called. */
    private void hand(String came) {
        if (isFinishing() || isDestroyed()) {
            return;
        }
        if (came != null) {
            keep(came);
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
