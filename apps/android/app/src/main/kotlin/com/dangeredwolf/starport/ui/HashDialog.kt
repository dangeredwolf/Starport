package com.dangeredwolf.starport.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.HashAlgorithm
import com.dangeredwolf.starport.core.HashProgress
import com.dangeredwolf.starport.core.Hashes
import com.dangeredwolf.starport.core.Hashing
import com.dangeredwolf.starport.core.hashAlgorithms
import com.dangeredwolf.starport.core.hashName
import com.dangeredwolf.starport.model.calculate
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.reason
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** Asks which hash to calculate, does that, and shows it. Closing it ends the calculation. */
@Composable
fun HashDialog(what: String, prepare: (HashAlgorithm) -> Hashing, onDismiss: () -> Unit) {
    var chosen by remember { mutableStateOf<Pair<HashAlgorithm, Hashing>?>(null) }
    when (val current = chosen) {
        null -> AlertDialog(
            onDismissRequest = onDismiss,
            icon = { Symbol(R.drawable.ic_tag) },
            title = { Text(localized(R.string.calculate_hash)) },
            text = {
                val algorithms = remember { hashAlgorithms() }
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    algorithms.forEachIndexed { index, algorithm ->
                        GroupRow(index, algorithms.size, hashName(algorithm)) { chosen = algorithm to prepare(algorithm) }
                    }
                }
            },
            confirmButton = { TextButton(onDismiss) { Text(localized(R.string.cancel)) } },
        )
        else -> Calculation(localized(R.string.hash_of, hashName(current.first), what), current.second, onDismiss)
    }
}

@Composable
private fun Calculation(title: String, hashing: Hashing, onDismiss: () -> Unit) {
    val context = LocalContext.current
    var progress by remember(hashing) { mutableStateOf(HashProgress(null, false)) }
    var hashes by remember(hashing) { mutableStateOf<Hashes?>(null) }
    var failure by remember(hashing) { mutableStateOf<String?>(null) }
    LaunchedEffect(hashing) {
        val watch = launch {
            while (true) {
                progress = hashing.progress()
                delay(200)
            }
        }
        try {
            hashes = hashing.calculate()
        } catch (error: Exception) {
            if (error.isCancellation) throw error
            failure = error.reason
        } finally {
            watch.cancel()
        }
    }
    val found = hashes
    val problem = failure
    AlertDialog(
        onDismissRequest = onDismiss,
        icon = { Symbol(R.drawable.ic_tag) },
        title = { Text(title, textAlign = TextAlign.Center) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(12.dp)) {
                when {
                    found != null -> {
                        SelectionContainer { Text(found.text.trimEnd(), fontFamily = FontFamily.Monospace) }
                        Text(
                            localized(if (found.byServer) R.string.calculated_on_the_server else R.string.calculated_after_downloading),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                    problem != null -> Text(problem)
                    else -> {
                        Text(localized(if (progress.isDownloading) R.string.downloading_to_calculate_the_hash else R.string.calculating))
                        val permille = progress.permille
                        if (permille == null) LinearWavyProgressIndicator(Modifier.fillMaxWidth())
                        else LinearWavyProgressIndicator({ permille.toInt() / 1000f }, Modifier.fillMaxWidth())
                    }
                }
            }
        },
        confirmButton = {
            if (found != null) Button({
                copyText(context, found.text)
                onDismiss()
            }) { Text(localized(R.string.copy)) }
        },
        dismissButton = {
            TextButton(onDismiss) { Text(localized(if (found == null && problem == null) R.string.cancel else R.string.close)) }
        },
    )
}
