package com.dangeredwolf.starport.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.MediumFlexibleTopAppBar
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.BuildConfig
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.ClearRule
import com.dangeredwolf.starport.core.ConflictRule
import com.dangeredwolf.starport.core.HistoryRule
import com.dangeredwolf.starport.core.SettingChange
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.model.countText
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount

/** A screen of rows, not wider than is good to read. */
@Composable
fun RowsScreen(
    title: String, snackbars: SnackbarHostState, onBack: () -> Unit, actions: @Composable () -> Unit = {},
    floatingActionButton: @Composable () -> Unit = {}, content: @Composable ColumnScope.() -> Unit,
) {
    val scrolling = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    Scaffold(
        Modifier.nestedScroll(scrolling.nestedScrollConnection),
        topBar = {
            MediumFlexibleTopAppBar(
                { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                navigationIcon = { ActionButton(R.drawable.ic_arrow_back, localized(R.string.back), onClick = onBack) },
                actions = { actions() }, colors = barColors(), scrollBehavior = scrolling,
            )
        },
        snackbarHost = { SnackbarHost(snackbars) }, floatingActionButton = floatingActionButton, containerColor = backdrop,
    ) { padding ->
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(padding).padding(12.dp, 4.dp, 12.dp, 96.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) { Column(Modifier.widthIn(max = 640.dp).fillMaxWidth(), content = content) }
    }
}

@Composable
fun Note(text: String) = Text(
    text, Modifier.padding(16.dp, 8.dp), color = MaterialTheme.colorScheme.onSurfaceVariant,
    style = MaterialTheme.typography.bodySmall,
)

@Composable
private fun SwitchRow(
    index: Int, count: Int, title: String, icon: Int, isOn: Boolean, detail: String? = null, onChange: (Boolean) -> Unit,
) = SegmentedListItem(
    checked = isOn, onCheckedChange = onChange, shapes = ListItemDefaults.segmentedShapes(index, count),
    modifier = Modifier.segmentGap(index, count),
    leadingContent = { Symbol(icon) }, supportingContent = detail?.let { { Text(it) } }, trailingContent = { Switch(isOn, null) },
    // The switch says it already.
    colors = rowColors().run {
        copy(
            selectedContainerColor = containerColor, selectedContentColor = contentColor,
            selectedLeadingContentColor = leadingContentColor, selectedSupportingContentColor = supportingContentColor,
            selectedTrailingContentColor = trailingContentColor,
        )
    },
) { Text(title) }

/** One of a few things, which are in a menu. */
@Composable
private fun <T> ChoiceRow(
    index: Int, count: Int, title: String, icon: Int, choices: List<Pair<T, String>>, selected: T, onChoose: (T) -> Unit,
) = Box {
    var isOpen by remember { mutableStateOf(false) }
    GroupRow(
        index, count, title, detail = choices.firstOrNull { it.first == selected }?.second, icon = icon,
        trailing = { Symbol(R.drawable.ic_expand_more) },
    ) { isOpen = true }
    Box(Modifier.align(Alignment.BottomEnd)) {
        DropdownMenu(isOpen, { isOpen = false }) {
            for ((choice, name) in choices) {
                MenuEntry(name, trailingIcon = if (choice == selected) ({ Symbol(R.drawable.ic_check) }) else null) {
                    isOpen = false
                    onChoose(choice)
                }
            }
        }
    }
}

@Composable
fun SettingsScreen(nav: Navigator, snackbars: SnackbarHostState) {
    val app = LocalStage.current.app
    val context = LocalContext.current
    val preferences = app.preferences
    val keys by app.keys.keys.collectAsStateWithLifecycle()
    RowsScreen(localized(R.string.settings), snackbars, nav::back) {
        GroupRow(
            0, 2, localized(R.string.ssh_keys), icon = R.drawable.ic_vpn_key,
            detail = keys.size.takeIf { it > 0 }?.let { localizedCount(R.plurals.keys, it.toLong()) },
        ) { nav.open(Keys) }
        SwitchRow(
            1, 2, localized(R.string.show_servers_in_file_picker), R.drawable.ic_folder, preferences.isProviding,
        ) {
            preferences.isProviding = it
            StarportDocuments.serversChanged(context)
        }
        Note(localized(R.string.changes_in_other_apps_upload_automatically))
        SectionTitle(localized(R.string.browsing))
        SwitchRow(0, 2, localized(R.string.folders_on_top), R.drawable.ic_sort, preferences.foldersOnTop) { preferences.foldersOnTop = it }
        SwitchRow(1, 2, localized(R.string.show_hidden_files), R.drawable.ic_visibility, preferences.showsHiddenFiles) {
            preferences.showsHiddenFiles = it
        }
        SectionTitle(localized(R.string.transfers))
        val settings = preferences.settings
        // The core allows as many as this.
        val counts = (1u..20u).map { it to countText(it.toLong()) }
        ChoiceRow(
            0, 7, localized(R.string.if_a_file_exists), R.drawable.ic_copy,
            listOf(
                ConflictRule.ASK to localized(R.string.ask),
                ConflictRule.KEEP_BOTH to localized(R.string.keep_both),
                ConflictRule.REPLACE to localized(R.string.replace),
                ConflictRule.SKIP to localized(R.string.skip),
            ),
            settings.conflicts,
        ) { preferences.change(SettingChange.Conflicts(it)) }
        SwitchRow(
            1, 7, localized(R.string.resume_when_starport_opens), R.drawable.ic_play, settings.resumeTransfers,
            localized(R.string.unfinished_transfers_go_on_by_themselves),
        ) { preferences.change(SettingChange.ResumeTransfers(it)) }
        SwitchRow(
            2, 7, localized(R.string.try_again_automatically), R.drawable.ic_refresh, settings.retryTransfers,
            localized(R.string.when_the_connection_to_a_server_is_lost),
        ) { preferences.change(SettingChange.RetryTransfers(it)) }
        ChoiceRow(
            3, 7, localized(R.string.transfers_at_once), R.drawable.ic_transfers, counts, settings.maxTransfers,
        ) { preferences.change(SettingChange.MaxTransfers(it)) }
        ChoiceRow(
            4, 7, localized(R.string.at_once_per_server), R.drawable.ic_server, counts, settings.maxTransfersPerServer,
        ) { preferences.change(SettingChange.MaxTransfersPerServer(it)) }
        ChoiceRow(
            5, 7, localized(R.string.clear_finished_transfers_from_list), R.drawable.ic_check,
            listOf(
                ClearRule.NEVER to localized(R.string.never), ClearRule.WHEN_DONE to localized(R.string.immediately),
                ClearRule.AFTER_FIVE_MINUTES to localized(R.string.after_5_minutes),
                ClearRule.AFTER_ONE_HOUR to localized(R.string.after_1_hour),
            ),
            settings.clearTransfers,
        ) { preferences.change(SettingChange.ClearTransfers(it)) }
        ChoiceRow(
            6, 7, localized(R.string.keep_finished_transfers), R.drawable.ic_archive,
            listOf(
                HistoryRule.UNTIL_QUIT to localized(R.string.until_starport_quits),
                HistoryRule.ONE_DAY to localized(R.string.for_1_day), HistoryRule.ONE_WEEK to localized(R.string.for_1_week),
                HistoryRule.FOREVER to localized(R.string.forever),
            ),
            settings.transferHistory,
        ) { preferences.change(SettingChange.TransferHistory(it)) }
        Note(localized(R.string.what_is_not_finished_always_stays))
        SectionTitle(localized(R.string.about))
        GroupRow(0, 1, localized(R.string.version), detail = BuildConfig.VERSION_NAME, icon = R.drawable.ic_info)
    }
}
