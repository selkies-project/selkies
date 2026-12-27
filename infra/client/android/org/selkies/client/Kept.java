/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

package org.selkies.client;

import android.app.Activity;
import android.app.DownloadManager;
import android.content.Intent;
import android.media.MediaScannerConnection;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/**
 * Where the program puts what its user downloads, and how that is opened, for
 * crates/selkies-app/src/kept_phone.rs. It is the phone's own folder of downloads, which every program
 * for files shows.
 */
public final class Kept {
    /** How long the system may take to say how others are to call a file, in seconds. */
    private static final long PATIENCE = 10;

    private Kept() {}

    /** The folder. */
    public static String folder() {
        return Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS).getPath();
    }

    /** Whether the user has to allow it. Since Android 11 a program may put files there, and sees no others. */
    public static boolean asks() {
        return Build.VERSION.SDK_INT < 30;
    }

    /**
     * Shows a file in the program its user has for such, or the downloads where there is none, and says
     * whether either came. Not for the program's main thread.
     */
    public static boolean open(Activity from, String path) throws InterruptedException {
        Uri[] known = new Uri[1];
        CountDownLatch told = new CountDownLatch(1);
        // Another program is given no path, but the address the system has for the file.
        MediaScannerConnection.scanFile(from.getApplicationContext(), new String[] {path}, null, (file, address) -> {
            known[0] = address;
            told.countDown();
        });
        if (told.await(PATIENCE, TimeUnit.SECONDS) && known[0] != null) {
            String kind = from.getContentResolver().getType(known[0]);
            Intent view = new Intent(Intent.ACTION_VIEW)
                    .setDataAndType(known[0], kind == null ? "application/octet-stream" : kind)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
            if (start(from, view)) {
                return true;
            }
        }
        return start(from, new Intent(DownloadManager.ACTION_VIEW_DOWNLOADS));
    }

    private static boolean start(Activity from, Intent what) {
        try {
            from.startActivity(what);
            return true;
        } catch (RuntimeException none) {
            return false;
        }
    }
}
