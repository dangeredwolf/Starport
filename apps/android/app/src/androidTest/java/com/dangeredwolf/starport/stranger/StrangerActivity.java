package com.dangeredwolf.starport.stranger;

import android.app.Activity;
import android.net.Uri;
import android.os.Bundle;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * Another app, which edits the text files that it is given: it adds a line. In Java because the libraries of
 * Kotlin come with Starport, and are not there in this process.
 */
public class StrangerActivity extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Uri file = getIntent().getData();
        new Thread(() -> {
            try {
                ByteArrayOutputStream text = new ByteArrayOutputStream();
                try (InputStream input = getContentResolver().openInputStream(file)) {
                    input.transferTo(text);
                }
                text.write("a line by a stranger\n".getBytes());
                try (OutputStream output = getContentResolver().openOutputStream(file, "wt")) {
                    text.writeTo(output);
                }
            } catch (IOException error) {
                throw new RuntimeException(error);
            }
            runOnUiThread(this::finish);
        }).start();
    }
}
