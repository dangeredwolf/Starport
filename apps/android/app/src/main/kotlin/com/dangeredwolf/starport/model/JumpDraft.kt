package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.core.Jump
import com.dangeredwolf.starport.core.JumpChoices
import com.dangeredwolf.starport.core.StarportException

/** What a form says about which SSH servers to go through: a choice, and what was typed if it takes that. */
data class JumpDraft(
    private val choices: JumpChoices,
    val titles: List<String> = choices.titles(),
    val selected: Int = choices.selected().toInt(),
    val typed: String = choices.typed(),
) {
    /** Whether it is a server that is not in the list, which has to be typed. */
    val isOther: Boolean get() = selected == titles.lastIndex

    /** `null` if something was typed that makes no sense, or nothing at all. */
    val jumps: List<Jump>?
        get() = try {
            choices.through(selected.toUInt(), typed)
        } catch (_: StarportException) {
            null
        }
}
