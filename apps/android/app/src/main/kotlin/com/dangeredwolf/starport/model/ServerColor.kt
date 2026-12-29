package com.dangeredwolf.starport.model

import androidx.annotation.StringRes
import androidx.compose.ui.graphics.Color
import com.dangeredwolf.starport.R
import java.util.Locale

/** What color the icon of a server can have in lists, if the user prefers something else than the usual one. */
enum class ServerColor(
    /** On something light. */
    val onLight: Color,
    /** On something dark. */
    val onDark: Color,
    @param:StringRes private val titleText: Int,
) {
    RED(Color(0xFFC62828), Color(0xFFFF8A80), R.string.color_red),
    ORANGE(Color(0xFFBF4A00), Color(0xFFFFAB70), R.string.color_orange),
    YELLOW(Color(0xFF8A6700), Color(0xFFF5CF5B), R.string.color_yellow),
    GREEN(Color(0xFF2E7D32), Color(0xFF81C784), R.string.color_green),
    TEAL(Color(0xFF00747E), Color(0xFF5CD5DE), R.string.color_teal),
    BLUE(Color(0xFF1565C0), Color(0xFF82B9FF), R.string.color_blue),
    PURPLE(Color(0xFF7B1FA2), Color(0xFFD39DF0), R.string.color_purple),
    PINK(Color(0xFFC2185B), Color(0xFFFF90BC), R.string.color_pink),
    GRAY(Color(0xFF5F6670), Color(0xFFB0B7C0), R.string.color_gray);

    /** What it is saved as, in all apps. */
    val id: String = name.lowercase(Locale.ROOT)
    val title: String get() = localized(titleText)

    companion object {
        /** Nothing for the usual one, or one that only a newer version knows. */
        fun of(id: String?): ServerColor? = entries.firstOrNull { it.id == id }
    }
}
