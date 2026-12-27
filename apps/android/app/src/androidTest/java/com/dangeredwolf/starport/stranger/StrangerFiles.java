package com.dangeredwolf.starport.stranger;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;

/** A folder in another app, which does not mind that names repeat. Files contain what they are known by. */
public class StrangerFiles extends ContentProvider {
    private static final String[][] TOP = {
        {"one", "same.txt"}, {"two", "same.txt"}, {"three", "a/b"}, {"four", "a_b"},
        {"folder-one", "folder.d"}, {"folder-two", "folder.d"},
    };

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] arguments, String order) {
        MatrixCursor cursor = new MatrixCursor(projection);
        String id = DocumentsContract.getDocumentId(uri);
        if (!uri.getLastPathSegment().equals("children")) add(cursor, id, id);
        else if (id.equals("top")) for (String[] child : TOP) add(cursor, child[0], child[1]);
        else add(cursor, "in-" + id, "inside.txt");
        return cursor;
    }

    private void add(MatrixCursor cursor, String id, String name) {
        boolean isFolder = id.startsWith("folder");
        cursor.newRow()
            .add(Document.COLUMN_DOCUMENT_ID, id)
            .add(Document.COLUMN_DISPLAY_NAME, name)
            .add(Document.COLUMN_MIME_TYPE, isFolder ? Document.MIME_TYPE_DIR : "text/plain");
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        return openPipeHelper(uri, "text/plain", null, DocumentsContract.getDocumentId(uri), (output, u, t, o, id) -> {
            try (FileOutputStream stream = new FileOutputStream(output.getFileDescriptor())) {
                stream.write(id.getBytes());
            } catch (IOException error) {
                throw new RuntimeException(error);
            }
        });
    }

    @Override
    public String getType(Uri uri) {
        return "text/plain";
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        throw new UnsupportedOperationException();
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] arguments) {
        throw new UnsupportedOperationException();
    }

    @Override
    public int delete(Uri uri, String selection, String[] arguments) {
        throw new UnsupportedOperationException();
    }
}
