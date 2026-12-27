package com.dangeredwolf.starport.model

import android.webkit.MimeTypeMap
import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind

/** What can be told about a file by its name. A server's files are not here to look at. */
object FileKinds {
    enum class Look(@param:DrawableRes val icon: Int, @param:StringRes private val text: Int?) {
        FOLDER(R.drawable.ic_folder, R.string.folder),
        LINK(R.drawable.ic_link, R.string.link),
        IMAGE(R.drawable.ic_image, R.string.image),
        MOVIE(R.drawable.ic_movie, R.string.video),
        AUDIO(R.drawable.ic_audio, R.string.audio),
        PDF(R.drawable.ic_pdf, R.string.pdf_document),
        ARCHIVE(R.drawable.ic_archive, R.string.archive),
        TABLE(R.drawable.ic_table, R.string.spreadsheet),
        SLIDES(R.drawable.ic_slideshow, R.string.presentation),
        DOCUMENT(R.drawable.ic_description, R.string.document),
        SCRIPT(R.drawable.ic_terminal, R.string.script),
        CODE(R.drawable.ic_code, R.string.source_code),
        DATA(R.drawable.ic_data_object, R.string.data),
        TEXT(R.drawable.ic_description, R.string.text),
        FONT(R.drawable.ic_font, R.string.font),
        DATABASE(R.drawable.ic_database, R.string.database),
        CERTIFICATE(R.drawable.ic_certificate, R.string.certificate),
        APP(R.drawable.ic_android, R.string.android_app),
        PLAIN(R.drawable.ic_draft, null);

        val description: String? get() = text?.let { localized(it) }
    }

    private val looks: Map<String, Look> = buildMap {
        fun add(look: Look, extensions: String) = extensions.split(' ').forEach { put(it, look) }
        add(Look.IMAGE, "jpg jpeg png gif webp heic heif avif bmp tif tiff svg ico raw dng cr2 nef arw psd")
        add(Look.MOVIE, "mp4 m4v mov mkv webm avi mpg mpeg wmv flv 3gp ts m2ts")
        add(Look.AUDIO, "mp3 m4a aac flac wav ogg oga opus aiff aif wma mid midi")
        add(Look.PDF, "pdf")
        add(Look.ARCHIVE, "zip tar gz tgz bz2 tbz xz txz zst 7z rar jar war iso dmg img cab deb rpm lz4 br")
        add(Look.TABLE, "xls xlsx xlsm ods csv tsv numbers")
        add(Look.SLIDES, "ppt pptx odp key")
        add(Look.DOCUMENT, "doc docx odt rtf pages epub")
        add(Look.SCRIPT, "sh bash zsh fish bat cmd ps1 command")
        add(
            Look.CODE,
            "c h cc cpp cxx hpp m mm swift kt kts java scala groovy rs go py rb php pl pm lua js mjs cjs jsx tsx " +
                "vue svelte cs fs vb r jl dart ex exs erl hs clj html htm xhtml css scss sass less xml xsl gradle " +
                "cmake make mk tf dockerfile"
        )
        add(Look.DATA, "json json5 jsonc yaml yml toml plist")
        add(
            Look.TEXT,
            "txt text md markdown rst log cfg cnf conf config crontab env htaccess ini lock properties service " +
                "socket timer srt vtt tex bib diff patch asc nfo"
        )
        add(Look.FONT, "ttf otf ttc woff woff2")
        add(Look.DATABASE, "db sqlite sqlite3 mdb sql")
        add(Look.CERTIFICATE, "pem crt cer der p12 pfx csr")
        add(Look.APP, "apk aab")
    }

    /** Files that are best known by their whole name. */
    private val names = mapOf(
        "dockerfile" to Look.CODE, "makefile" to Look.CODE, "readme" to Look.TEXT, "license" to Look.TEXT,
        ".htaccess" to Look.TEXT, ".env" to Look.TEXT, ".bashrc" to Look.SCRIPT, ".zshrc" to Look.SCRIPT,
        ".profile" to Look.SCRIPT, ".bash_profile" to Look.SCRIPT,
    )

    private fun look(name: String): Look =
        looks[FileItem.extensionOf(name)] ?: names[name.lowercase()] ?: when (
            mimeType(name).substringBefore('/')
        ) {
            "image" -> Look.IMAGE
            "video" -> Look.MOVIE
            "audio" -> Look.AUDIO
            "text" -> Look.TEXT
            "font" -> Look.FONT
            else -> Look.PLAIN
        }

    fun look(item: FileItem): Look = when (item.kind) {
        EntryKind.DIRECTORY -> Look.FOLDER
        EntryKind.SYMLINK -> Look.LINK
        EntryKind.FILE, EntryKind.OTHER -> look(item.name)
    }

    fun describe(item: FileItem): String {
        val extension = item.extension
        val look = look(item)
        return look.description?.let {
            if (extension.isEmpty() || item.kind == EntryKind.SYMLINK || look == Look.PDF) it
            else localized(R.string.kind_and_extension, it, extension.uppercase())
        } ?: if (extension.isEmpty() || extension.length > 8) localized(R.string.file)
        else localized(R.string.file_what, extension.uppercase())
    }

    private val textLooks = setOf(Look.SCRIPT, Look.CODE, Look.DATA, Look.TEXT)

    /** Never empty. What Android does not know may still be text. */
    fun mimeType(name: String): String {
        val extension = FileItem.extensionOf(name)
        // Some of Android's own answers are of no use here, like video for TypeScript.
        when (extension) {
            "tsx", "jsx", "vue", "svelte" -> return "text/plain"
            "md", "markdown" -> return "text/markdown"
            "json" -> return "application/json"
        }
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension)
            ?: if ((looks[extension] ?: names[name.lowercase()]) in textLooks) "text/plain"
            else "application/octet-stream"
    }

    /** Whether to show a file even though it could be edited as text, as there is more to it. */
    fun isBetterShown(name: String): Boolean = when (looks[FileItem.extensionOf(name)]) {
        Look.IMAGE, Look.MOVIE, Look.AUDIO, Look.PDF, Look.ARCHIVE, Look.TABLE, Look.SLIDES, Look.DOCUMENT,
        Look.FONT, Look.APP -> true
        else -> FileItem.extensionOf(name) in setOf("vcf", "ics", "sqlite", "sqlite3")
    }

    /** By looking inside. */
    fun looksLikeText(start: ByteArray): Boolean = start.all {
        val byte = it.toInt() and 0xff
        // Whatever the encoding, text has no control characters but these.
        byte >= 0x20 || byte in 0x08..0x0d || byte == 0x1b
    }
}
