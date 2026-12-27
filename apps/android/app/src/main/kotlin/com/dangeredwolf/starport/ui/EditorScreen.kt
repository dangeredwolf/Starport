package com.dangeredwolf.starport.ui

import android.annotation.SuppressLint
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.Editable
import android.text.InputType
import android.text.Spanned
import android.text.TextWatcher
import android.text.style.BackgroundColorSpan
import android.util.TypedValue
import android.view.Gravity
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.viewmodel.compose.viewModel
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.Failure
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.transfers.Staging

@Composable
fun EditorScreen(editor: Editor, nav: Navigator, snackbars: SnackbarHostState) {
    val stage = LocalStage.current
    val preferences = stage.app.preferences
    val model = viewModel { EditorModel(stage, editor.server, editor.path, stage.app.connections.sudo(editor.server) != null) }
    SideEffect { model.enterSudo = { ordinary, task -> nav.enterSudo(ordinary, stage, task) } }
    val field = remember { FieldHolder() }
    var search by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(model.isClosed) { if (model.isClosed) nav.back() }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { model.keepDraft() }
    BackHandler(model.isEdited) { model.close() }
    BackHandler(search != null) { search = null }
    KeyHandler { event ->
        val isCommand = event.isCtrlPressed || event.isMetaPressed
        when {
            isCommand && event.keyCode == KeyEvent.KEYCODE_S -> model.save()
            isCommand && event.keyCode == KeyEvent.KEYCODE_F -> search = search ?: ""
            event.keyCode == KeyEvent.KEYCODE_ESCAPE && search != null -> search = null
            else -> return@KeyHandler false
        }
        true
    }

    Scaffold(
        topBar = {
            Column {
                TopAppBar(
                    title = { Text(model.name, maxLines = 1, overflow = TextOverflow.MiddleEllipsis) },
                    subtitle = {
                        Text(if (model.isEdited) localized(R.string.edited) else model.server.title, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    },
                    navigationIcon = { ActionButton(R.drawable.ic_close, localized(R.string.close)) { model.close() } },
                    actions = {
                        if (!model.isLoading && model.error == null) {
                            // Phones have no room for these up here.
                            if (!isCompact()) UndoButtons(field)
                            EditorMenu(model, preferences.wrapsLines, { preferences.wrapsLines = it }) { search = "" }
                            Box(Modifier.padding(horizontal = 8.dp), contentAlignment = Alignment.Center) {
                                if (model.isSaving) CircularProgressIndicator(Modifier.padding(horizontal = 16.dp).size(24.dp))
                                else Button(model::save, enabled = model.isEdited) { Text(localized(R.string.save)) }
                            }
                        }
                    },
                )
                search?.let { text -> SearchBar(text, field, { search = it }) { search = null } }
            }
        },
        snackbarHost = { SnackbarHost(snackbars) },
        containerColor = MaterialTheme.colorScheme.surface,
    ) { padding ->
        val inside = Modifier.fillMaxSize().padding(padding).consumeWindowInsets(padding)
        val error = model.error
        when {
            error != null -> {
                val failure = Failure.of(error, model.server, stage.app)
                EmptyState(R.drawable.ic_cloud_off, localized(R.string.could_not_open, model.name), inside, failure.detail, isProblem = true) {
                    Button({ model.load() }) { Text(localized(R.string.try_again)) }
                }
            }
            model.isLoading -> Box(inside) { Loading() }
            else -> Column(inside.imePadding()) {
                // Undoing must not lead back into another text.
                key(model.edition) {
                    TextEditor(model, field, preferences.wrapsLines, Modifier.weight(1f).fillMaxWidth())
                }
                if (WindowInsets.isImeVisible && search == null) KeyBar(field)
            }
        }
    }
}

@Composable
private fun EditorMenu(model: EditorModel, wrapsLines: Boolean, onWrap: (Boolean) -> Unit, onFind: () -> Unit) {
    var isOpen by remember { mutableStateOf(false) }
    val context = LocalContext.current
    val stage = LocalStage.current
    Box {
        ActionButton(R.drawable.ic_more_vert, localized(R.string.more)) { isOpen = true }
        DropdownMenu(isOpen, { isOpen = false }) {
            MenuEntry(localized(R.string.find), R.drawable.ic_search) {
                isOpen = false
                onFind()
            }
            MenuEntry(localized(R.string.wrap_lines), if (wrapsLines) R.drawable.ic_check else R.drawable.ic_wrap_text) { onWrap(!wrapsLines) }
            MenuEntry(localized(R.string.share), R.drawable.ic_share) {
                isOpen = false
                stage.attempt(localized(R.string.could_not_share, model.name)) {
                    val file = Staging(context).take(model.buffer.toString(), model.name)
                    context.startActivity(FileActions.shareIntent(context, listOf(file)))
                }
            }
            MenuEntry(localized(R.string.copy_address), R.drawable.ic_link) {
                isOpen = false
                copyText(context, model.server.address(model.path))
            }
            MenuEntry(localized(R.string.discard_changes), R.drawable.ic_delete, enabled = model.isEdited, isDestructive = model.isEdited) {
                isOpen = false
                model.revert()
            }
        }
    }
}

@Composable
private fun UndoButtons(field: FieldHolder) {
    ActionButton(R.drawable.ic_undo, localized(R.string.undo)) { field.view?.onTextContextMenuItem(android.R.id.undo) }
    ActionButton(R.drawable.ic_redo, localized(R.string.redo)) { field.view?.onTextContextMenuItem(android.R.id.redo) }
}

/** The text field, for the buttons around it. */
class FieldHolder {
    var view: EditText? = null

    /** Android does not show what is selected while the focus is elsewhere. */
    private var mark: BackgroundColorSpan? = null

    fun insert(text: String) {
        val view = view ?: return
        val start = minOf(view.selectionStart, view.selectionEnd).coerceAtLeast(0)
        view.text.replace(start, maxOf(view.selectionStart, view.selectionEnd, start), text)
    }

    fun press(code: Int) {
        view?.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, code))
        view?.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, code))
    }

    /** Goes to the next place that has `query`, starting over at the end. Returns which one of how many it is. */
    fun find(query: String, isForward: Boolean, isTyping: Boolean): Pair<Int, Int> {
        val view = view ?: return 0 to 0
        unmark()
        if (query.isEmpty()) return 0 to 0
        val text = view.text.toString()
        val places = generateSequence(text.indexOf(query, ignoreCase = true)) {
            text.indexOf(query, it + query.length, ignoreCase = true)
        }.takeWhile { it >= 0 }.toList()
        if (places.isEmpty()) return 0 to 0
        val from = view.selectionStart
        val index = when {
            isTyping -> places.indexOfFirst { it >= from }.takeIf { it >= 0 } ?: 0
            isForward -> places.indexOfFirst { it > from }.takeIf { it >= 0 } ?: 0
            else -> places.indexOfLast { it < from }.takeIf { it >= 0 } ?: places.lastIndex
        }
        view.setSelection(places[index], places[index] + query.length)
        view.bringPointIntoView(places[index])
        mark = BackgroundColorSpan(view.highlightColor).also {
            view.text.setSpan(it, places[index], places[index] + query.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
        return index + 1 to places.size
    }

    fun unmark() {
        mark?.let { view?.text?.removeSpan(it) }
        mark = null
    }
}

/** Android's own text field. Unlike that of Compose, it is up to files of more than a few pages. */
@SuppressLint("ClickableViewAccessibility")
@Composable
private fun TextEditor(model: EditorModel, field: FieldHolder, wrapsLines: Boolean, modifier: Modifier) {
    val colors = MaterialTheme.colorScheme
    val current by rememberUpdatedState(model)
    AndroidView(
        modifier = modifier,
        factory = { context ->
            object : EditText(context) {
                override fun onKeyDown(code: Int, event: KeyEvent): Boolean {
                    if (code == KeyEvent.KEYCODE_TAB && event.hasNoModifiers()) {
                        field.insert("\t")
                        return true
                    }
                    return super.onKeyDown(code, event)
                }
            }.apply {
                val space = (16 * resources.displayMetrics.density).toInt()
                setPadding(space, space / 2, space, space * 2)
                background = null
                gravity = Gravity.TOP or Gravity.START
                typeface = Typeface.MONOSPACE
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                // Files on servers are mostly not prose, and "smart" quotes would break them.
                inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                    InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN
                isVerticalScrollBarEnabled = true
                contentDescription = localized(R.string.contents_of, current.name)
                setEditableFactory(object : Editable.Factory() {
                    // Not a copy, so that the text outlives this view.
                    override fun newEditable(source: CharSequence) = source as? Editable ?: super.newEditable(source)
                })
                setText(current.buffer)
                addTextChangedListener(object : TextWatcher {
                    override fun beforeTextChanged(text: CharSequence?, start: Int, count: Int, after: Int) {}
                    override fun onTextChanged(text: CharSequence?, start: Int, before: Int, count: Int) {
                        if (before > 0 || count > 0) current.changed()
                    }
                    override fun afterTextChanged(text: Editable?) {}
                })
                field.view = this
                setSelection(0)
                // For those who have a keyboard. It takes being on screen.
                post { requestFocus() }
            }
        },
        update = { view ->
            view.setTextColor(colors.onSurface.toArgb())
            view.highlightColor = colors.primary.copy(alpha = 0.35f).toArgb()
            view.setHorizontallyScrolling(!wrapsLines)
            view.isHorizontalScrollBarEnabled = !wrapsLines
            val density = view.resources.displayMetrics.density
            view.textCursorDrawable = GradientDrawable().apply {
                setColor(colors.primary.toArgb())
                setSize((2 * density).toInt(), 0)
            }
        },
        onRelease = { if (field.view === it) field.view = null },
    )
}

@Composable
private fun SearchBar(text: String, field: FieldHolder, onChange: (String) -> Unit, onClose: () -> Unit) {
    var result by remember { mutableStateOf<Pair<Int, Int>?>(null) }
    val focus = remember { FocusRequester() }
    val go = { isForward: Boolean -> result = field.find(text, isForward, isTyping = false) }
    LaunchedEffect(Unit) { focus.requestFocus() }
    DisposableEffect(field) { onDispose { field.unmark() } }
    Row(Modifier.fillMaxWidth().padding(horizontal = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        TextField(
            text,
            {
                onChange(it)
                result = if (it.isEmpty()) null else field.find(it, isForward = true, isTyping = true)
            },
            Modifier.weight(1f).focusRequester(focus), placeholder = { Text(localized(R.string.find)) }, singleLine = true,
            suffix = {
                result?.let { (index, count) ->
                    Text(if (count == 0) localized(R.string.not_found) else localized(R.string.part_of_whole, index, count))
                }
            },
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
            keyboardActions = KeyboardActions(onSearch = { go(true) }),
            colors = plainFieldColors(),
        )
        ActionButton(R.drawable.ic_expand_less, localized(R.string.previous)) { go(false) }
        ActionButton(R.drawable.ic_expand_more, localized(R.string.next)) { go(true) }
        ActionButton(R.drawable.ic_close, localized(R.string.close_search), onClick = {
            onClose()
            field.view?.requestFocus()
        })
    }
}

/** What is needed all the time in code and settings, but is hard to get at on the keyboard of a phone. */
@Composable
private fun KeyBar(field: FieldHolder) = Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
    Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
        if (isCompact()) UndoButtons(field)
        ActionButton(R.drawable.ic_tab, localized(R.string.tab)) { field.insert("\t") }
        ActionButton(R.drawable.ic_chevron_left, localized(R.string.left)) { field.press(KeyEvent.KEYCODE_DPAD_LEFT) }
        ActionButton(R.drawable.ic_chevron_right, localized(R.string.right)) { field.press(KeyEvent.KEYCODE_DPAD_RIGHT) }
        for (key in "/-_=\"'{}()[]<>|$#;:\\&*~`") {
            TextButton({ field.insert(key.toString()) }, Modifier.size(44.dp, 48.dp), contentPadding = PaddingValues(0.dp)) {
                Text(
                    key.toString(), color = LocalContentColor.current, fontFamily = FontFamily.Monospace,
                    style = MaterialTheme.typography.titleMedium,
                )
            }
        }
    }
}
