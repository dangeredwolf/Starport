package com.dangeredwolf.starport.model

import android.content.Context
import android.content.SharedPreferences
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.edit
import com.dangeredwolf.starport.core.AppSettings
import com.dangeredwolf.starport.core.ConflictAnswer
import com.dangeredwolf.starport.core.SettingChange
import com.dangeredwolf.starport.core.SettingsStore
import java.io.File
import kotlin.properties.ReadWriteProperty
import kotlin.reflect.KProperty
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow

/** The same everywhere, and remembered. What shows them is updated by itself. */
class Preferences(context: Context, folder: File) {
    /** What only concerns this app, such as how files are shown. */
    private val store: SharedPreferences = context.getSharedPreferences("preferences", Context.MODE_PRIVATE)

    private val shared = SettingsStore(folder.path)
    var settings: AppSettings by mutableStateOf(shared.current())
        private set
    private val edits = MutableSharedFlow<Unit>(extraBufferCapacity = 1)

    /** The settings are not what they were, for those that do not show them. */
    val changes: SharedFlow<Unit> = edits.asSharedFlow()

    fun change(change: SettingChange) {
        if (!shared.change(change)) return
        settings = shared.current()
        edits.tryEmit(Unit)
    }

    var showsHiddenFiles: Boolean
        get() = settings.showHiddenFiles
        set(value) = change(SettingChange.ShowHiddenFiles(value))
    var foldersOnTop: Boolean
        get() = settings.foldersOnTop
        set(value) = change(SettingChange.FoldersOnTop(value))

    /** Whether other apps get to see servers in Android's file picker. */
    var isProviding: Boolean
        get() = settings.showInFiles
        set(value) = change(SettingChange.ShowInFiles(value))

    /** How long transfers stay in the list once they are done. Nothing if they stay. */
    val clearDelay: Duration? get() = shared.clearDelayMilliseconds()?.toLong()?.milliseconds

    /** What to do with everything whose name is taken. Nothing if the user wants to be asked. */
    fun conflictAnswer(): ConflictAnswer? = shared.conflictAnswer()

    var showsGrid by toggle("ShowGrid", false)
    var wrapsLines by toggle("WrapLines", true)
    private var sortKey by text("SortKey", FileOrder.Key.NAME.name)
    private var sortsUpwards by toggle("SortAscending", true)

    var order: FileOrder
        get() = FileOrder(
            FileOrder.Key.entries.firstOrNull { it.name == sortKey } ?: FileOrder.Key.NAME, sortsUpwards, foldersOnTop,
        )
        set(value) {
            sortKey = value.key.name
            sortsUpwards = value.ascending
        }

    private fun toggle(key: String, default: Boolean) =
        Stored(store.getBoolean(key, default)) { store.edit { putBoolean(key, it) } }

    private fun text(key: String, default: String) =
        Stored(store.getString(key, default) ?: default) { store.edit { putString(key, it) } }

    private class Stored<T>(initial: T, private val save: (T) -> Unit) : ReadWriteProperty<Any?, T> {
        private var state by mutableStateOf(initial)
        override fun getValue(thisRef: Any?, property: KProperty<*>) = state
        override fun setValue(thisRef: Any?, property: KProperty<*>, value: T) {
            state = value
            save(value)
        }
    }
}
