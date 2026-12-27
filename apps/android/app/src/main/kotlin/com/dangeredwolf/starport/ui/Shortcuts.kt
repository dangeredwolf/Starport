package com.dangeredwolf.starport.ui

import android.content.Context
import android.util.Log
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.localized

/** Servers, when holding the app's icon and when sharing something from another app. */
object Shortcuts {
    /** Also in shortcuts.xml. */
    private const val CATEGORY = "com.dangeredwolf.starport.SERVER"

    fun update(context: Context, servers: List<SavedServer>) {
        val count = minOf(4, ShortcutManagerCompat.getMaxShortcutCountPerActivity(context))
        val shortcuts = servers.take(count).mapIndexed { index, server ->
            ShortcutInfoCompat.Builder(context, server.id)
                .setShortLabel(server.title.ifEmpty { localized(R.string.server) })
                .setIcon(IconCompat.createWithResource(context, R.mipmap.ic_launcher))
                .setIntent(MainActivity.open(context, server))
                .setCategories(setOf(CATEGORY))
                .setLongLived(true)
                .setRank(index)
                .build()
        }
        // Not worth more than this. Android limits how often it can be done.
        runCatching {
            ShortcutManagerCompat.removeLongLivedShortcuts(
                context,
                ShortcutManagerCompat.getDynamicShortcuts(context).map { it.id } - servers.map { it.id }.toSet(),
            )
            ShortcutManagerCompat.setDynamicShortcuts(context, shortcuts)
        }.onFailure { Log.w("Starport", "Cannot update shortcuts", it) }
    }

    fun used(context: Context, server: SavedServer) = ShortcutManagerCompat.reportShortcutUsed(context, server.id)
}
