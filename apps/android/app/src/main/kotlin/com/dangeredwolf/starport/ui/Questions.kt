package com.dangeredwolf.starport.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.TextFieldLineLimits
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.rememberTextFieldState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialogDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedSecureTextField
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.model.Answer
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Question

/** Asks what servers and Android want to know. Every activity has one of these. */
@Composable
fun QuestionHost(app: AppModel) {
    val open by app.dialogs.open.collectAsStateWithLifecycle()
    open?.let { asked ->
        // The next question can follow without a frame in between. What was typed must not carry over to it.
        key(asked) { QuestionDialog(asked.question) { asked.answer(it) } }
    }

    val presence by app.dialogs.presence.collectAsStateWithLifecycle()
    val context = LocalContext.current
    LaunchedEffect(presence) { presence?.let { it.answer(confirmPresence(context, it.title)) } }

    val request by app.permissions.open.collectAsStateWithLifecycle()
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        app.permissions.open.value?.answered()
    }
    LaunchedEffect(request) { request?.let { launcher.launch(it.permission) } }
}

@Composable
fun QuestionDialog(question: Question, onAnswer: (Answer) -> Unit) {
    val text = if (question.field?.isSecret == true) remember(question) { TextFieldState() }
    else rememberTextFieldState()
    var isOn by remember(question) { mutableStateOf(question.toggleIsOn) }
    val focus = remember(question) { FocusRequester() }
    val answer = { choice: Int? -> onAnswer(Answer(choice, text.text.toString(), question.toggle != null && isOn)) }
    LaunchedEffect(question) { if (question.field != null) focus.requestFocus() }

    Dialog({ answer(null) }, DialogProperties(dismissOnClickOutside = false, usePlatformDefaultWidth = false)) {
        Surface(
            Modifier.padding(24.dp).widthIn(max = 460.dp), shape = AlertDialogDefaults.shape,
            color = AlertDialogDefaults.containerColor,
        ) {
            val colors = MaterialTheme.colorScheme
            Column(
                Modifier.verticalScroll(rememberScrollState()).padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Symbol(
                    question.icon, Modifier.align(Alignment.CenterHorizontally),
                    tint = if (question.isWarning) colors.error else colors.secondary,
                )
                Text(
                    question.title, Modifier.fillMaxWidth().semantics { heading() }, textAlign = TextAlign.Center,
                    style = MaterialTheme.typography.headlineSmall,
                )
                if (question.message.isNotEmpty()) {
                    Text(question.message, color = colors.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)
                }
                question.fingerprint?.let { (title, value) ->
                    Surface(shape = MaterialTheme.shapes.large, color = colors.surfaceContainerHighest) {
                        Column(Modifier.fillMaxWidth().padding(16.dp, 12.dp), Arrangement.spacedBy(4.dp)) {
                            Text(title, color = colors.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
                            SelectionContainer {
                                Text(value, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium)
                            }
                        }
                    }
                }
                question.field?.let { field ->
                    val modifier = Modifier.fillMaxWidth().focusRequester(focus)
                    val keyboard = KeyboardOptions(
                        autoCorrectEnabled = false, imeAction = ImeAction.Go,
                        keyboardType = if (field.isSecret) KeyboardType.Password else KeyboardType.Ascii,
                    )
                    if (field.isSecret) OutlinedSecureTextField(
                        text, modifier, label = { Text(field.prompt) }, keyboardOptions = keyboard,
                        onKeyboardAction = { answer(0) },
                    ) else OutlinedTextField(
                        text, modifier, label = { Text(field.prompt) }, keyboardOptions = keyboard,
                        lineLimits = TextFieldLineLimits.SingleLine,
                        onKeyboardAction = { answer(0) },
                    )
                }
                question.toggle?.let { toggle ->
                    Row(
                        Modifier.fillMaxWidth().heightIn(min = 48.dp).toggleable(isOn, role = Role.Checkbox) { isOn = it },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Checkbox(isOn, null, Modifier.padding(end = 12.dp))
                        Text(toggle, style = MaterialTheme.typography.bodyMedium)
                    }
                }
                Column(Modifier.fillMaxWidth(), Arrangement.spacedBy(4.dp)) {
                    question.choices.forEachIndexed { index, choice ->
                        val action = { answer(index) }
                        val modifier = Modifier.fillMaxWidth()
                        when {
                            choice.isDestructive -> TextButton(
                                action, modifier, colors = ButtonDefaults.textButtonColors(contentColor = colors.error),
                            ) { Text(choice.title) }
                            index == 0 && !question.isWarning -> Button(action, modifier) { Text(choice.title) }
                            else -> FilledTonalButton(action, modifier) { Text(choice.title) }
                        }
                    }
                    // The safe way out is what stands out when something is wrong.
                    if (question.isWarning) Button({ answer(null) }, Modifier.fillMaxWidth()) { Text(question.wayOut) }
                    else TextButton({ answer(null) }, Modifier.fillMaxWidth()) { Text(question.wayOut) }
                }
            }
        }
    }
}
