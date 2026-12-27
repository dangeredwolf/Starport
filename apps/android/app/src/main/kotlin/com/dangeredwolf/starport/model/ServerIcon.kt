package com.dangeredwolf.starport.model

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import com.dangeredwolf.starport.R
import java.util.Locale

/** What a server can look like in lists, if the user prefers something else than the usual icon. */
enum class ServerIcon(@param:DrawableRes val symbol: Int, @param:StringRes private val titleText: Int) {
    SERVER(R.drawable.ic_server, R.string.server),
    DESKTOP(R.drawable.ic_desktop, R.string.icon_desktop),
    LAPTOP(R.drawable.ic_laptop, R.string.icon_laptop),
    DRIVE(R.drawable.ic_drive, R.string.icon_drive),
    DATABASE(R.drawable.ic_database, R.string.icon_database),
    BUCKET(R.drawable.ic_inbox, R.string.bucket),
    CLOUD(R.drawable.ic_bucket, R.string.icon_cloud),
    GLOBE(R.drawable.ic_globe, R.string.icon_globe),
    NETWORK(R.drawable.ic_network, R.string.icon_network),
    HOME(R.drawable.ic_home, R.string.icon_home),
    OFFICE(R.drawable.ic_office, R.string.icon_office),
    WORK(R.drawable.ic_work, R.string.icon_work),
    TERMINAL(R.drawable.ic_terminal, R.string.icon_terminal),
    CODE(R.drawable.ic_code, R.string.icon_code),
    PACKAGE(R.drawable.ic_package, R.string.icon_package),
    LOCK(R.drawable.ic_lock, R.string.icon_lock),
    PHOTOS(R.drawable.ic_image, R.string.icon_photos),
    MOVIES(R.drawable.ic_movie, R.string.icon_movies),
    MUSIC(R.drawable.ic_music, R.string.icon_music),
    BOOKS(R.drawable.ic_books, R.string.icon_books),
    GAMES(R.drawable.ic_games, R.string.icon_games),
    STAR(R.drawable.ic_star, R.string.icon_star);

    /** What it is saved as, in all apps. */
    val id: String = name.lowercase(Locale.ROOT)
    val title: String get() = localized(titleText)

    companion object {
        /** Nothing for the usual one, or one that only a newer version knows. */
        fun of(id: String?): ServerIcon? = entries.firstOrNull { it.id == id }
    }
}
