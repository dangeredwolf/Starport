package com.dangeredwolf.starport.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonGroupDefaults
import androidx.compose.material3.ExposedDropdownMenu
import androidx.compose.material3.ExposedDropdownMenuAnchorType
import androidx.compose.material3.ExposedDropdownMenuBox
import androidx.compose.material3.ExposedDropdownMenuDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.ToggleButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusDirection
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.PrivateKey
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerColor
import com.dangeredwolf.starport.model.ServerDraft
import com.dangeredwolf.starport.model.ServerIcon
import com.dangeredwolf.starport.model.ServerList
import com.dangeredwolf.starport.model.localized

/** What is filled in, which outlasts the form while the user is adding a key. */
@Stable
class ServerFormState(initial: SavedServer?, val isSaved: Boolean, val servers: ServerList) {
    val isBlank = initial == null
    var draft by mutableStateOf(ServerDraft(initial ?: SavedServer(), servers))
    var isKept by mutableStateOf(true)

    /** While the user is adding a key, the ones there were before. */
    var knownKeys by mutableStateOf<Set<String>?>(null)
}

/** Asks how to reach a server, to connect to a new one or change a saved one. */
@Composable
fun ServerForm(
    state: ServerFormState, onDismiss: () -> Unit, onAddKey: () -> Unit,
    /** The server, and whether to keep it in the list. */
    onDone: (SavedServer, Boolean) -> Unit,
) {
    val isSaved = state.isSaved
    var draft by state::draft
    var isKept by state::isKept
    val focus = remember { FocusRequester() }
    val manager = LocalFocusManager.current
    val keys by LocalStage.current.app.keys.keys.collectAsStateWithLifecycle()
    val finish = {
        if (draft.isComplete) {
            val keeps = isSaved || isKept
            onDone(draft.server.run { if (keeps) this else copy(requiresPresence = false) }, keeps)
        }
    }
    LaunchedEffect(Unit) {
        val known = state.knownKeys
        if (known == null) {
            if (state.isBlank) focus.requestFocus()
        } else {
            // Whoever adds a key from here wants to use it for this server.
            keys.lastOrNull { it.id !in known }?.let { draft = draft.copy(sshKey = it.id) }
            state.knownKeys = null
        }
    }

    @Composable
    fun Entry(
        label: String, value: String, hint: String, modifier: Modifier = Modifier, keyboard: KeyboardType = KeyboardType.Text,
        capitalization: KeyboardCapitalization = KeyboardCapitalization.None, isLast: Boolean = false,
        onChange: (String) -> Unit,
    ) = OutlinedTextField(
        value, onChange, modifier.fillMaxWidth(), label = { Text(label) }, placeholder = { Text(hint) }, singleLine = true,
        keyboardOptions = KeyboardOptions(
            capitalization, autoCorrectEnabled = false, keyboardType = keyboard,
            imeAction = if (isLast) ImeAction.Done else ImeAction.Next,
        ),
        keyboardActions = KeyboardActions(
            onNext = { manager.moveFocus(FocusDirection.Next) }, onDone = { finish() },
        ),
    )

    Panel(
        localized(if (isSaved) R.string.edit_server else R.string.connect_to_server), onDismiss,
        actions = {
            Button(finish, Modifier.padding(end = 12.dp), enabled = draft.isComplete) {
                Text(localized(if (isSaved) R.string.save else R.string.connect))
            }
        },
    ) { padding ->
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(padding).padding(start = 24.dp, end = 24.dp, bottom = 24.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Choices(ServerDraft.Family.entries, draft.family, { it.title }) { draft = draft.with(it) }
            if (draft.family.kinds.size > 1) {
                Choices(draft.family.kinds, draft.kind, { it.encryption }) { draft = draft.copy(kind = it) }
            }
            val isSftp = draft.kind == SavedServer.Kind.SFTP
            // Without any keys, there is nothing to say about which one is used.
            if (!isSftp || keys.isNotEmpty() || draft.sshKey != null) Text(
                draft.note, style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.run { if (draft.isRisky) error else onSurfaceVariant },
            )
            val isS3 = draft.kind.isS3
            val isSmb = draft.kind.isSmb
            val isNfs = draft.kind == SavedServer.Kind.NFS
            Entry(
                localized(if (isS3) R.string.endpoint else R.string.server), draft.host, if (isS3) SavedServer.AMAZON else "example.com",
                Modifier.focusRequester(focus).onFocusChanged { if (!it.isFocused) draft = draft.takenApart() },
                KeyboardType.Uri,
            ) { draft = draft.withHost(it) }
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Entry(
                    localized(if (isS3) R.string.access_key else if (isNfs) R.string.user_id else R.string.user), draft.user,
                    localized(
                        if (draft.needsUser) R.string.required else if (isSmb) R.string.guest
                        else if (isNfs) R.string.nobody else R.string.anonymous,
                    ),
                    Modifier.weight(2f),
                    KeyboardType.Email,
                ) { draft = draft.copy(user = it) }
                Entry(
                    localized(R.string.port), draft.port, draft.kind.defaultPort.toString(), Modifier.weight(1f), KeyboardType.Number,
                ) { draft = draft.copy(port = it.filter(Char::isDigit).take(5)) }
            }
            if (isSftp) KeyChoice(
                keys, draft.sshKey,
                onAdd = {
                    state.knownKeys = keys.map { it.id }.toSet()
                    onAddKey()
                },
            ) { draft = draft.copy(sshKey = it) }
            Entry(
                localized(if (isS3) R.string.bucket else if (isSmb) R.string.shared_folder else R.string.folder), draft.folder,
                if (isS3) localized(R.string.all_buckets) else if (isSmb) localized(R.string.all_shares) else if (isNfs) localized(R.string.all_shared_folders)
                else localized(if (draft.kind.isWebDav) R.string.from_url else R.string.home_folder),
                keyboard = KeyboardType.Uri,
            ) { draft = draft.copy(folder = it) }
            if (isS3) Entry(localized(R.string.region), draft.region, localized(R.string.automatic)) { draft = draft.copy(region = it) }
            if (draft.kind.canJump) {
                val jumps = draft.jumps
                Menu(localized(R.string.connect_through), jumps.titles[jumps.selected]) { close ->
                    jumps.titles.forEachIndexed { index, title ->
                        MenuEntry(title) {
                            close()
                            draft = draft.copy(jumps = jumps.copy(selected = index))
                        }
                    }
                }
                if (jumps.isOther) {
                    Entry(localized(R.string.jump_host), jumps.typed, "user@host:port", keyboard = KeyboardType.Uri) {
                        draft = draft.copy(jumps = jumps.copy(typed = it))
                    }
                }
                val route = state.servers.route(draft.server)
                (route ?: localized(R.string.separate_several_servers_with_commas).takeIf { jumps.isOther })?.let {
                    Text(
                        it, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            Entry(
                localized(R.string.name), draft.name, localized(R.string.optional), capitalization = KeyboardCapitalization.Words, isLast = true,
            ) { draft = draft.copy(name = it) }
            val icon = ServerIcon.of(draft.icon)
            Menu(localized(R.string.icon), icon?.title ?: localized(R.string.automatic), icon?.symbol) { close ->
                MenuEntry(localized(R.string.automatic)) {
                    close()
                    draft = draft.copy(icon = null)
                }
                ServerIcon.entries.forEach {
                    MenuEntry(it.title, it.symbol) {
                        close()
                        draft = draft.copy(icon = it.id)
                    }
                }
            }
            val color = ServerColor.of(draft.iconColor)
            Menu(
                localized(R.string.icon_color), color?.title ?: localized(R.string.automatic),
                color?.let { R.drawable.ic_circle }, color?.tint,
            ) { close ->
                MenuEntry(localized(R.string.automatic)) {
                    close()
                    draft = draft.copy(iconColor = null)
                }
                ServerColor.entries.forEach {
                    MenuEntry(it.title, R.drawable.ic_circle, iconTint = it.tint) {
                        close()
                        draft = draft.copy(iconColor = it.id)
                    }
                }
            }
            if (!isSaved) Row(
                Modifier.fillMaxWidth().toggleable(isKept, role = Role.Switch) { isKept = it }.padding(vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(localized(R.string.save_server), Modifier.weight(1f))
                Switch(isKept, null)
            }
            // It goes by the servers in the list.
            if (isSaved || isKept) Row(
                Modifier.fillMaxWidth().toggleable(draft.requiresPresence, role = Role.Switch) {
                    draft = draft.copy(requiresPresence = it)
                }.padding(vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f).padding(end = 12.dp)) {
                    Text(localized(R.string.require_screen_lock))
                    Text(
                        localized(R.string.require_screen_lock_explanation),
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Switch(draft.requiresPresence, null)
            }
        }
    }
}

/** Which SSH key to use, by its `id`, or `null` for all of them. */
@Composable
private fun KeyChoice(keys: List<PrivateKey>, chosen: String?, onAdd: () -> Unit, onChoose: (String?) -> Unit) {
    val name = if (chosen == null) localized(R.string.automatic)
    else keys.firstOrNull { it.id == chosen }?.name ?: localized(R.string.deleted_key)
    Menu(localized(R.string.ssh_key), name) { close ->
        fun choose(id: String?) {
            close()
            onChoose(id)
        }
        MenuEntry(localized(R.string.automatic)) { choose(null) }
        keys.forEach { key -> MenuEntry(key.name) { choose(key.id) } }
        HorizontalDivider(Modifier.padding(vertical = 4.dp))
        MenuEntry(localized(R.string.add_ssh_key_ellipsis), R.drawable.ic_add) {
            close()
            onAdd()
        }
    }
}

/** A field with a menu. Its entries get what closes it. */
@Composable
private fun Menu(
    label: String, value: String, @DrawableRes icon: Int? = null, iconTint: Color? = null,
    entries: @Composable ColumnScope.(close: () -> Unit) -> Unit,
) {
    var isOpen by remember { mutableStateOf(false) }
    ExposedDropdownMenuBox(isOpen, { isOpen = it }) {
        OutlinedTextField(
            value, {}, Modifier.menuAnchor(ExposedDropdownMenuAnchorType.PrimaryNotEditable).fillMaxWidth(),
            readOnly = true, label = { Text(label) }, singleLine = true,
            leadingIcon = icon?.let { { Symbol(it, tint = iconTint ?: LocalContentColor.current) } },
            trailingIcon = { ExposedDropdownMenuDefaults.TrailingIcon(isOpen) },
        )
        ExposedDropdownMenu(isOpen, { isOpen = false }) { entries { isOpen = false } }
    }
}

/** A few things to choose from, side by side. */
@Composable
fun <T> Choices(options: List<T>, selected: T, title: (T) -> String, onChoose: (T) -> Unit) = Row(
    Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(ButtonGroupDefaults.ConnectedSpaceBetween),
) {
    options.forEachIndexed { index, option ->
        ToggleButton(
            checked = option == selected, onCheckedChange = { onChoose(option) },
            modifier = Modifier.weight(1f).semantics { role = Role.RadioButton },
            shapes = when (index) {
                0 -> ButtonGroupDefaults.connectedLeadingButtonShapes()
                options.lastIndex -> ButtonGroupDefaults.connectedTrailingButtonShapes()
                else -> ButtonGroupDefaults.connectedMiddleButtonShapes()
            },
            contentPadding = PaddingValues(horizontal = 8.dp),
        ) { Text(title(option), maxLines = 1, overflow = TextOverflow.Ellipsis) }
    }
}
