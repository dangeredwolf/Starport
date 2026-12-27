package com.dangeredwolf.starport.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.triStateToggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TriStateCheckbox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.ModeEdit
import com.dangeredwolf.starport.core.changeMode
import com.dangeredwolf.starport.core.modeText
import com.dangeredwolf.starport.core.parseMode
import com.dangeredwolf.starport.model.localized

private val classes get() = listOf(localized(R.string.owner), localized(R.string.group), localized(R.string.others))
private val rights get() = listOf(localized(R.string.read), localized(R.string.write), localized(R.string.execute))
private val special get() = listOf(localized(R.string.set_user_id), localized(R.string.set_group_id), localized(R.string.sticky))

/** What a box shows. Mixed if some files have it and others do not, which stays that way unless it is changed. */
private fun ModeEdit.state(permission: UInt): ToggleableState = when {
    mixed and permission != 0u -> ToggleableState.Indeterminate
    on and permission != 0u -> ToggleableState.On
    else -> ToggleableState.Off
}

/** Asks for permissions. They are there twice: as boxes to check, and as a number. */
@Composable
fun PermissionsDialog(what: String, initial: ModeEdit, onDismiss: () -> Unit, onApply: (ModeEdit) -> Unit) {
    var edit by remember { mutableStateOf(initial) }
    var octal by remember { mutableStateOf(modeText(initial).orEmpty()) }
    // Without a number, files may stay different, but only those that are.
    val isValid = octal == modeText(edit).orEmpty() || parseMode(octal) != null

    fun toggle(permission: UInt) {
        edit = changeMode(edit, permission, edit.state(permission) != ToggleableState.On)
        octal = modeText(edit).orEmpty()
    }

    AlertDialog(
        onDismissRequest = onDismiss,
        icon = { Symbol(R.drawable.ic_lock) },
        title = { Text(localized(R.string.permissions_of, what), textAlign = TextAlign.Center) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                val quiet = MaterialTheme.colorScheme.onSurfaceVariant
                // Each box says it all.
                Row(Modifier.fillMaxWidth().clearAndSetSemantics {}) {
                    Box(Modifier.weight(1.2f))
                    for (right in rights) {
                        Text(
                            right, Modifier.weight(1f), quiet, textAlign = TextAlign.Center,
                            style = MaterialTheme.typography.labelMedium,
                        )
                    }
                }
                classes.forEachIndexed { row, name ->
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        Text(name, Modifier.weight(1.2f).clearAndSetSemantics {})
                        rights.forEachIndexed { column, right ->
                            val permission = 0x100u shr (3 * row + column)
                            Box(Modifier.weight(1f), Alignment.Center) {
                                TriStateCheckbox(
                                    edit.state(permission), { toggle(permission) },
                                    Modifier.semantics { contentDescription = "$name: $right" },
                                )
                            }
                        }
                    }
                }
                special.forEachIndexed { index, name ->
                    val permission = 0x800u shr index
                    val state = edit.state(permission)
                    Row(
                        Modifier.fillMaxWidth().heightIn(min = 48.dp)
                            .triStateToggleable(state, role = Role.Checkbox) { toggle(permission) },
                        Arrangement.spacedBy(12.dp), Alignment.CenterVertically,
                    ) {
                        TriStateCheckbox(state, null)
                        Text(name)
                    }
                }
                OutlinedTextField(
                    octal,
                    {
                        octal = it
                        parseMode(it)?.let { typed -> edit = typed }
                    },
                    Modifier.fillMaxWidth().padding(top = 8.dp),
                    label = { Text(localized(R.string.octal)) }, placeholder = { Text(localized(R.string.mixed)) }, singleLine = true, isError = !isValid,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions { if (isValid) onApply(edit) },
                )
            }
        },
        confirmButton = { Button(onClick = { onApply(edit) }, enabled = isValid) { Text(localized(R.string.apply)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(localized(R.string.cancel)) } },
    )
}
