/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

package org.selkies.client;

import android.app.Activity;
import android.content.ClipData;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;

/**
 * Has the user pick files, or a place to save one, in the system's own picker, for
 * crates/selkies-app/src/aids_phone.rs. NativeActivity tells nobody what an activity it started
 * answers, so this one starts the picker. It shows nothing itself.
 *
 * <p>Files are handed over open: an address of a content provider is no path, and a copy of a film
 * would need its room twice. They are opened beside the program's threads, as a provider may have to
 * fetch the file first.
 */
public final class Picked extends Activity {
    /** To pick one file, several, or a place to save one. */
    private static final int ONE = 0;
    private static final int SEVERAL = 1;
    private static final int PLACE = 2;

    private static final String QUESTION = "question";
    private static final String KIND = "kind";
    private static final String NAME = "name";
    private static final String ASKED = "asked";

    /** The question that is open, and its answer once there is one. */
    private static long question;
    private static String[] answer;

    /** Asks, in place of a question that is still open, which is answered with nothing. */
    public static void ask(Activity from, long id, int kind, String name) {
        synchronized (Picked.class) {
            question = id;
            answer = null;
            Picked.class.notifyAll();
        }
        try {
            from.startActivity(new Intent(from, Picked.class)
                    .putExtra(QUESTION, id).putExtra(KIND, kind).putExtra(NAME, name));
        } catch (RuntimeException refused) {
            answer(id, new String[0]);
        }
    }

    /**
     * Waits for the answer to a question. Each file is its open descriptor, which is the caller's to
     * close, or -1 where it could not be opened, a space, and its name.
     */
    public static synchronized String[] await(long id) throws InterruptedException {
        while (question == id && answer == null) {
            Picked.class.wait();
        }
        return question == id ? answer : new String[0];
    }

    /** Whether somebody waits for this answer still, who has the files from now on. */
    private static synchronized boolean answer(long id, String[] files) {
        if (question != id || answer != null) {
            return false;
        }
        answer = files;
        Picked.class.notifyAll();
        return true;
    }

    private long id;
    private boolean handedOn;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        Intent asked = getIntent();
        id = asked.getLongExtra(QUESTION, 0);
        // One the system made anew has its picker still.
        if (saved != null && saved.getBoolean(ASKED)) {
            return;
        }
        int kind = asked.getIntExtra(KIND, ONE);
        Intent picker = new Intent(kind == PLACE ? Intent.ACTION_CREATE_DOCUMENT : Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType(kind == PLACE ? "application/octet-stream" : "*/*");
        if (kind == PLACE) {
            picker.putExtra(Intent.EXTRA_TITLE, asked.getStringExtra(NAME));
        } else {
            picker.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, kind == SEVERAL);
        }
        try {
            startActivityForResult(picker, kind);
        } catch (RuntimeException none) {
            finish();
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle state) {
        super.onSaveInstanceState(state);
        state.putBoolean(ASKED, true);
    }

    @Override
    protected void onActivityResult(int kind, int result, Intent data) {
        super.onActivityResult(kind, result, data);
        List<Uri> files = result == RESULT_OK && data != null ? filesOf(data) : new ArrayList<>();
        if (!files.isEmpty()) {
            handedOn = true;
            int leave = kind == PLACE ? Intent.FLAG_GRANT_WRITE_URI_PERMISSION : Intent.FLAG_GRANT_READ_URI_PERMISSION;
            // The leave this activity got ends with it.
            for (Uri file : files) {
                try {
                    getContentResolver().takePersistableUriPermission(file, leave);
                } catch (RuntimeException refused) {
                    // It is opened as long as the system lets it be.
                }
            }
            Context context = getApplicationContext();
            long asked = id;
            Thread opening = new Thread(() -> open(context, asked, files, leave), "selkies-picked");
            opening.setDaemon(true);
            opening.start();
        }
        finish();
    }

    @Override
    protected void onDestroy() {
        super.onDestroy();
        if (isFinishing() && !handedOn) {
            answer(id, new String[0]);
        }
    }

    private static List<Uri> filesOf(Intent data) {
        List<Uri> files = new ArrayList<>();
        ClipData several = data.getClipData();
        for (int i = 0; several != null && i < several.getItemCount(); i++) {
            Uri file = several.getItemAt(i).getUri();
            if (file != null) {
                files.add(file);
            }
        }
        if (files.isEmpty() && data.getData() != null) {
            files.add(data.getData());
        }
        return files;
    }

    /** Opens the files and answers with them. */
    private static void open(Context context, long id, List<Uri> files, int leave) {
        boolean writes = leave == Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
        ContentResolver system = context.getContentResolver();
        List<ParcelFileDescriptor> opened = new ArrayList<>();
        List<String> names = new ArrayList<>();
        for (Uri file : files) {
            names.add(nameOf(system, file));
            ParcelFileDescriptor held = null;
            try {
                // Cut short first: "w" alone leaves the end of a longer file that is written over.
                held = system.openFileDescriptor(file, writes ? "wt" : "r");
                if (held != null && !writes && held.getStatSize() < 0) {
                    held = copy(context, held);
                }
            } catch (IOException | RuntimeException refused) {
                // Whoever asked is told that it is missing.
                held = null;
            }
            opened.add(held);
            try {
                system.releasePersistableUriPermission(file, leave);
            } catch (RuntimeException none) {
                // There was none to keep.
            }
        }
        String[] answered = new String[opened.size()];
        for (int i = 0; i < answered.length; i++) {
            ParcelFileDescriptor held = opened.get(i);
            answered[i] = (held == null ? -1 : held.getFd()) + " " + names.get(i);
        }
        synchronized (Picked.class) {
            boolean wanted = answer(id, answered);
            for (ParcelFileDescriptor held : opened) {
                if (held != null && wanted) {
                    held.detachFd();
                } else if (held != null) {
                    close(held);
                }
            }
        }
    }

    /** A file whose length nobody knows, such as one that is fetched as it is read, as one of the disk. */
    private static ParcelFileDescriptor copy(Context context, ParcelFileDescriptor from) throws IOException {
        File kept = File.createTempFile("picked", null, context.getCacheDir());
        try (InputStream in = new FileInputStream(from.getFileDescriptor());
                OutputStream out = new FileOutputStream(kept)) {
            byte[] part = new byte[1 << 16];
            for (int length; (length = in.read(part)) > 0; ) {
                out.write(part, 0, length);
            }
            from.checkError();
            return ParcelFileDescriptor.open(kept, ParcelFileDescriptor.MODE_READ_ONLY);
        } finally {
            close(from);
            // What is open stays until it is closed.
            kept.delete();
        }
    }

    private static void close(ParcelFileDescriptor file) {
        try {
            file.close();
        } catch (IOException gone) {
            // Nothing is lost with it.
        }
    }

    private static String nameOf(ContentResolver system, Uri file) {
        String[] wanted = {OpenableColumns.DISPLAY_NAME};
        try (Cursor found = system.query(file, wanted, null, null, null)) {
            if (found != null && found.moveToFirst() && found.getString(0) != null) {
                return found.getString(0);
            }
        } catch (RuntimeException refused) {
            // It has the end of its address for a name.
        }
        String last = file.getLastPathSegment();
        return last == null ? "file" : last;
    }
}
