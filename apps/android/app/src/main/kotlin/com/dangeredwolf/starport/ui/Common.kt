package com.dangeredwolf.starport.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ContainedLoadingIndicator
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.MenuDefaults
import androidx.compose.material3.OutlinedSecureTextField
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PlainTooltip
import androidx.compose.material3.Scaffold
import androidx.compose.material3.ScaffoldDefaults
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.material3.TooltipAnchorPosition
import androidx.compose.material3.TooltipBox
import androidx.compose.material3.TooltipDefaults
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.rememberTooltipState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.RectangleShape
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.core.view.WindowCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.transfers.fraction
import com.dangeredwolf.starport.transfers.progress
import com.dangeredwolf.starport.transfers.text
import kotlinx.coroutines.delay

@Composable
fun Symbol(@DrawableRes icon: Int, modifier: Modifier = Modifier, label: String? = null, tint: Color = LocalContentColor.current) {
    Icon(painterResource(icon), label, modifier, tint)
}

/** An icon that says what it does when held or pointed at. */
@Composable
fun ActionButton(
    @DrawableRes icon: Int, label: String, modifier: Modifier = Modifier, enabled: Boolean = true, onClick: () -> Unit,
) {
    TooltipBox(
        positionProvider = TooltipDefaults.rememberTooltipPositionProvider(TooltipAnchorPosition.Below),
        tooltip = { PlainTooltip { Text(label) } },
        state = rememberTooltipState(),
    ) {
        IconButton(onClick = onClick, modifier = modifier, enabled = enabled) { Symbol(icon, label = label) }
    }
}

@Composable
fun MenuEntry(
    text: String, @DrawableRes icon: Int? = null, enabled: Boolean = true, isDestructive: Boolean = false,
    iconTint: Color? = null, trailingIcon: (@Composable () -> Unit)? = null, onClick: () -> Unit,
) {
    val color = MaterialTheme.colorScheme.error
    DropdownMenuItem(
        text = { Text(text) },
        onClick = onClick,
        leadingIcon = icon?.let { { Symbol(it, tint = iconTint ?: LocalContentColor.current) } },
        trailingIcon = trailingIcon,
        enabled = enabled,
        colors = if (isDestructive) MenuDefaults.itemColors(textColor = color, leadingIconColor = color)
        else MenuDefaults.itemColors(),
    )
}

/** For where there would otherwise be nothing. */
@Composable
fun EmptyState(
    @DrawableRes icon: Int, title: String, modifier: Modifier = Modifier, detail: String = "", isProblem: Boolean = false,
    /** Whether this has the screen for itself, rather than being on one that scrolls already. */
    isAlone: Boolean = true, actions: @Composable ColumnScope.() -> Unit = {},
) {
    val size = if (isAlone) modifier.fillMaxSize().verticalScroll(rememberScrollState()) else modifier.fillMaxWidth()
    Box(size, contentAlignment = Alignment.Center) {
        Column(
            Modifier.widthIn(max = 440.dp).padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val colors = MaterialTheme.colorScheme
            Surface(
                shape = MaterialTheme.shapes.extraLarge,
                color = if (isProblem) colors.errorContainer else colors.secondaryContainer,
                contentColor = if (isProblem) colors.onErrorContainer else colors.onSecondaryContainer,
            ) {
                Symbol(icon, Modifier.padding(20.dp).size(36.dp))
            }
            Text(
                title, Modifier.padding(top = 8.dp).semantics { heading() }, textAlign = TextAlign.Center,
                style = MaterialTheme.typography.titleLargeEmphasized,
            )
            if (detail.isNotEmpty()) {
                Text(
                    detail, color = colors.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
                    // Lists of failed login attempts are easier to read lined up.
                    textAlign = if ("\n•" in detail) TextAlign.Start else TextAlign.Center,
                )
            }
            actions()
        }
    }
}

/** What this stage is busy with, once it takes long enough to be worth a mention. */
@Composable
fun BusyDialog(stage: Stage) {
    val busy = stage.busy ?: return
    var isShown by remember(busy) { mutableStateOf(false) }
    var beat by remember(busy) { mutableStateOf(0) }
    LaunchedEffect(busy) {
        delay(400)
        isShown = true
        while (true) {
            delay(200)
            beat++
        }
    }
    // A question that came up along the way goes first.
    val question by stage.app.dialogs.open.collectAsStateWithLifecycle()
    if (!isShown || question != null) return
    AlertDialog(
        onDismissRequest = {},
        confirmButton = { TextButton(onClick = { busy.cancel() }) { Text(localized(R.string.cancel)) } },
        title = { Text(busy.title, maxLines = 3, overflow = TextOverflow.Ellipsis) },
        text = {
            val progress = busy.job.takeIf { beat >= 0 }?.totals()?.progress
            val fraction = progress?.fraction?.takeIf { progress.totals.bytes > 0u }
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                if (fraction == null) LinearWavyProgressIndicator(Modifier.fillMaxWidth())
                else LinearWavyProgressIndicator({ fraction }, Modifier.fillMaxWidth())
                if (fraction != null) Text(progress.text)
            }
        },
    )
}

/** Shows what the stage has to say. */
@Composable
fun Messages(stage: Stage, host: SnackbarHostState) {
    LaunchedEffect(stage, host) {
        for (message in stage.messages) {
            val result = host.showSnackbar(
                message.text, message.action, withDismissAction = message.action == null && message.text.length > 60,
                duration = if (message.text.length > 60 || message.action != null) SnackbarDuration.Long
                else SnackbarDuration.Short,
            )
            if (result == SnackbarResult.ActionPerformed) message.onAction()
        }
    }
}

/** What rows are on, as they are brighter than that. */
val backdrop: Color @Composable get() = MaterialTheme.colorScheme.surfaceContainer

/** For lists on that. Android's own are darker than what they are on in dark mode, unlike its settings. */
@Composable
fun rowColors() = ListItemDefaults.segmentedColors(containerColor = MaterialTheme.colorScheme.surfaceBright)

@Composable
fun barColors() = TopAppBarDefaults.topAppBarColors(
    containerColor = backdrop, scrolledContainerColor = backdrop,
)

/** For text fields that are part of a bar. */
@Composable
fun plainFieldColors() = TextFieldDefaults.colors(
    focusedContainerColor = Color.Transparent, unfocusedContainerColor = Color.Transparent,
    focusedIndicatorColor = Color.Transparent, unfocusedIndicatorColor = Color.Transparent,
)

/** Keeps a row apart from the next one in its group, if there is one. */
fun Modifier.segmentGap(index: Int, count: Int): Modifier =
    padding(bottom = if (index < count - 1) ListItemDefaults.SegmentedGap else 0.dp)

/** Whether there is only room for one thing at a time. */
@Composable
fun isCompact(): Boolean = LocalWindowInfo.current.containerDpSize.width < 600.dp

/** All of the screen where there is not much of it, and otherwise a dialog. */
@Composable
fun Panel(
    title: String, onClose: () -> Unit, modifier: Modifier = Modifier, height: Dp = 640.dp,
    @DrawableRes closeIcon: Int = R.drawable.ic_close, closeLabel: String = localized(R.string.close),
    bottomBar: @Composable () -> Unit = {}, snackbarHost: @Composable () -> Unit = {},
    actions: @Composable RowScope.() -> Unit = {}, content: @Composable (PaddingValues) -> Unit,
) {
    val isCompact = isCompact()
    Dialog(onClose, DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false, dismissOnClickOutside = false)) {
        // Behind the status bar is the app when there is room for a dialog, and that is dimmed.
        val view = LocalView.current
        val isBright = isCompact && !isSystemInDarkTheme()
        SideEffect {
            val window = (view.parent as? DialogWindowProvider)?.window ?: return@SideEffect
            WindowCompat.getInsetsController(window, view).isAppearanceLightStatusBars = isBright
        }
        // The system does not do this for us with insets of our own.
        Box(Modifier.fillMaxSize().imePadding(), contentAlignment = Alignment.Center) {
            Surface(
                modifier = if (isCompact) modifier.fillMaxSize()
                else modifier.padding(24.dp).widthIn(max = 560.dp).heightIn(max = height),
                shape = if (isCompact) RectangleShape else MaterialTheme.shapes.extraLarge,
                color = backdrop,
            ) {
                val insets = if (isCompact) TopAppBarDefaults.windowInsets
                else WindowInsets(0)
                Scaffold(
                    containerColor = Color.Transparent,
                    contentWindowInsets = if (isCompact) ScaffoldDefaults.contentWindowInsets
                    else WindowInsets(0),
                    topBar = {
                        TopAppBar(
                            title = { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                            navigationIcon = { ActionButton(closeIcon, closeLabel, onClick = onClose) },
                            actions = actions, colors = barColors(), windowInsets = insets,
                        )
                    },
                    bottomBar = bottomBar, snackbarHost = snackbarHost, content = content,
                )
            }
        }
    }
}

@Composable
fun NameDialog(
    title: String, action: String, initial: String = "", detail: String = "", selectsStem: Boolean = false,
    /** Names of files cannot have this in them. */
    isFile: Boolean = true, onDismiss: () -> Unit,
    /** Goes below the name. */
    more: @Composable () -> Unit = {},
    onDone: (String) -> Unit,
) {
    var value by remember {
        val dot = initial.lastIndexOf('.')
        mutableStateOf(TextFieldValue(initial, TextRange(0, if (selectsStem && dot > 0) dot else initial.length)))
    }
    val name = value.text
    val isValid = name.isNotBlank() && (!isFile || name != "." && name != ".." && '/' !in name)
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(16.dp)) {
                if (detail.isNotEmpty()) Text(detail)
                OutlinedTextField(
                    value, { value = it }, Modifier.fillMaxWidth().focusRequester(focus),
                    label = { Text(localized(R.string.name)) }, singleLine = true, isError = isFile && '/' in name,
                    supportingText = if (isFile && '/' in name) ({ Text(localized(R.string.names_cannot_have_a_in_them)) }) else null,
                    keyboardOptions = plainKeyboard,
                    keyboardActions = KeyboardActions { if (isValid) onDone(name) },
                )
                more()
            }
        },
        confirmButton = { Button(onClick = { onDone(name) }, enabled = isValid) { Text(action) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(localized(R.string.cancel)) } },
    )
}

@Composable
fun SymlinkDialog(onDismiss: () -> Unit, onDone: (String, String) -> Unit) {
    var name by remember { mutableStateOf("") }
    var target by remember { mutableStateOf("") }
    val valid = name.isNotBlank() && name != "." && name != ".." && '/' !in name && target.isNotEmpty()
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(localized(R.string.new_symbolic_link)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(16.dp)) {
                OutlinedTextField(
                    name, { name = it }, Modifier.fillMaxWidth().focusRequester(focus),
                    label = { Text(localized(R.string.name)) }, singleLine = true, isError = '/' in name,
                    keyboardOptions = plainKeyboard.copy(imeAction = ImeAction.Next),
                )
                OutlinedTextField(
                    target, { target = it }, Modifier.fillMaxWidth(),
                    label = { Text(localized(R.string.target_path)) }, singleLine = true,
                    supportingText = { Text(localized(R.string.relative_paths_start_in_this_folder)) },
                    keyboardOptions = plainKeyboard,
                    keyboardActions = KeyboardActions { if (valid) onDone(name, target) },
                )
            }
        },
        confirmButton = { Button(onClick = { onDone(name, target) }, enabled = valid) { Text(localized(R.string.create)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(localized(R.string.cancel)) } },
    )
}

/** For a new one of Cryptomator. Calls back with its name, its password and whether to remember that. */
@Composable
fun VaultDialog(onDismiss: () -> Unit, onDone: (String, String, Boolean) -> Unit) {
    var name by remember { mutableStateOf("") }
    val password = remember { TextFieldState() }
    val again = remember { TextFieldState() }
    var isRemembered by remember { mutableStateOf(true) }
    val isSame = password.text.contentEquals(again.text)
    val valid = name.isNotBlank() && name != "." && name != ".." && '/' !in name && password.text.length >= 8 && isSame
    val done = { onDone(name, password.text.toString(), isRemembered) }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(localized(R.string.new_vault)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(16.dp)) {
                Text(localized(R.string.everything_in_it_is_encrypted))
                OutlinedTextField(
                    name, { name = it }, Modifier.fillMaxWidth().focusRequester(focus),
                    label = { Text(localized(R.string.name)) }, singleLine = true, isError = '/' in name,
                    keyboardOptions = plainKeyboard.copy(imeAction = ImeAction.Next),
                )
                val keyboard = KeyboardOptions(
                    autoCorrectEnabled = false, keyboardType = KeyboardType.Password, imeAction = ImeAction.Next,
                )
                OutlinedSecureTextField(
                    password, Modifier.fillMaxWidth(), label = { Text(localized(R.string.password)) },
                    supportingText = { Text(localized(R.string.at_least_8_characters)) }, keyboardOptions = keyboard,
                )
                OutlinedSecureTextField(
                    again, Modifier.fillMaxWidth(), label = { Text(localized(R.string.repeat_password)) },
                    isError = again.text.isNotEmpty() && !isSame,
                    keyboardOptions = keyboard.copy(imeAction = ImeAction.Done),
                    onKeyboardAction = { if (valid) done() },
                )
                Row(
                    Modifier.fillMaxWidth().heightIn(min = 48.dp)
                        .toggleable(isRemembered, role = Role.Checkbox) { isRemembered = it },
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Checkbox(isRemembered, null, Modifier.padding(end = 12.dp))
                    Text(localized(R.string.remember_on_this_device), style = MaterialTheme.typography.bodyMedium)
                }
            }
        },
        confirmButton = { Button(onClick = done, enabled = valid) { Text(localized(R.string.create)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(localized(R.string.cancel)) } },
    )
}

/** For names and addresses, which are not prose. */
val plainKeyboard = KeyboardOptions(
    capitalization = KeyboardCapitalization.None, autoCorrectEnabled = false,
    imeAction = ImeAction.Done,
)

/** Makes sure of something that cannot be undone. */
@Composable
fun ConfirmDialog(
    title: String, detail: String, action: String, @DrawableRes icon: Int = R.drawable.ic_delete,
    onDismiss: () -> Unit, onConfirm: () -> Unit,
) = AlertDialog(
    onDismissRequest = onDismiss,
    icon = { Symbol(icon) },
    title = { Text(title) },
    text = { Text(detail) },
    confirmButton = {
        val colors = MaterialTheme.colorScheme
        Button(onClick = onConfirm, colors = ButtonDefaults.buttonColors(colors.error, colors.onError)) { Text(action) }
    },
    dismissButton = { TextButton(onClick = onDismiss) { Text(localized(R.string.cancel)) } },
)

@Composable
fun SectionTitle(text: String, modifier: Modifier = Modifier) = Text(
    text, modifier.padding(start = 16.dp, top = 20.dp, end = 16.dp, bottom = 8.dp).semantics { heading() },
    color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.labelLargeEmphasized,
)

/** One of a few rows that belong together. */
@Composable
fun GroupRow(
    index: Int, count: Int, title: String, modifier: Modifier = Modifier, detail: String? = null,
    @DrawableRes icon: Int? = null, iconTint: Color? = null, trailing: (@Composable () -> Unit)? = null,
    onClick: (() -> Unit)? = null,
) {
    val shapes = ListItemDefaults.segmentedShapes(index, count)
    val gap = modifier.segmentGap(index, count)
    val leading: (@Composable () -> Unit)? = icon?.let { { Symbol(it, tint = iconTint ?: LocalContentColor.current) } }
    val supporting: (@Composable () -> Unit)? = detail?.let { { Text(it) } }
    if (onClick == null) SegmentedListItem(shapes, gap, true, leading, trailing, null, supporting, colors = rowColors()) { Text(title) }
    else SegmentedListItem(onClick, shapes, gap, true, leading, trailing, null, supporting, colors = rowColors()) { Text(title) }
}

@Composable
fun Loading(text: String? = null, onCancel: (() -> Unit)? = null) = Box(Modifier.fillMaxSize(), Alignment.Center) {
    // What is there in an instant should not flicker.
    var isShown by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        delay(250)
        isShown = true
    }
    if (isShown) Column(
        horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(16.dp),
        modifier = Modifier.padding(32.dp),
    ) {
        ContainedLoadingIndicator(Modifier.size(56.dp))
        if (text != null) Text(text, textAlign = TextAlign.Center, color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (onCancel != null) TextButton(onClick = onCancel) { Text(localized(R.string.cancel)) }
    }
}

@Composable
fun ButtonLabel(@DrawableRes icon: Int, text: String) = Row(verticalAlignment = Alignment.CenterVertically) {
    Symbol(icon, Modifier.padding(end = 8.dp).size(18.dp))
    Text(text)
}
