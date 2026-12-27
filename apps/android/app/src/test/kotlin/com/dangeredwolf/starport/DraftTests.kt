package com.dangeredwolf.starport

import com.dangeredwolf.starport.edits.Draft
import com.dangeredwolf.starport.edits.Drafts
import com.dangeredwolf.starport.edits.TextFormat
import com.dangeredwolf.starport.model.SavedJump
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DraftTests {
    @get:Rule
    val folder = TemporaryFolder()
    private val drafts by lazy { Drafts(folder.root) }
    private val path = ServerPath("/site.conf")

    private val withKeys = listOf(null, "key-1", "key-2").map {
        SavedServer(host = "example.com", user = "me", sshKey = it)
    }
    private val withRegions = listOf(null, "eu-west-1", "us-east-1").map {
        SavedServer(kind = SavedServer.Kind.S3, host = "store.example.com", user = "me", region = it)
    }

    private val withJumps = listOf(emptyList(), listOf(SavedJump(server = "bastion")), listOf(SavedJump(host = "gate"))).map {
        SavedServer(host = "example.com", user = "me", through = it)
    }

    private fun draft(server: SavedServer, text: String) =
        Draft(server, path, version = null, text = text, format = TextFormat())

    private fun texts(servers: List<SavedServer>) = servers.map { drafts.find(it, path)?.text }

    private fun checkApart(servers: List<SavedServer>) {
        servers.forEachIndexed { index, server -> drafts.keep(draft(server, "$index")) }
        assertEquals(listOf("0", "1", "2"), texts(servers))
        drafts.remove(servers[1], path)
        assertEquals(listOf("0", null, "2"), texts(servers))
        drafts.remove(servers[0], path)
        assertEquals(listOf(null, null, "2"), texts(servers))
    }

    private fun checkEarlier(servers: List<SavedServer>) {
        // All of them used the name that only the first one has now.
        drafts.keep(draft(servers[0], ""))
        folder.root.listFiles()!!.single().writeText(json.encodeToString(draft(servers[1], "mine")))
        assertNull(drafts.find(servers[0], path))
        // As when the file is opened there.
        drafts.remove(servers[0], path)
        assertEquals(listOf(null, "mine", null), texts(servers))
        drafts.remove(servers[1], path)
        assertNull(drafts.find(servers[1], path))
    }

    @Test
    fun otherKeysHaveOtherDrafts() = checkApart(withKeys)

    @Test
    fun otherRegionsHaveOtherDrafts() = checkApart(withRegions)

    @Test
    fun otherWaysThereHaveOtherDrafts() = checkApart(withJumps)

    @Test
    fun earlierDraftsGoToTheirKey() = checkEarlier(withKeys)

    @Test
    fun earlierDraftsGoToTheirRegion() = checkEarlier(withRegions)

    @Test
    fun whatMakesNoDifferenceIsIgnored() {
        val server = withKeys[0]
        drafts.keep(draft(server, "mine"))
        val same = listOf(
            server.copy(id = "other", name = "Other", folder = "/srv"), server.copy(sshKey = ""), server.copy(region = ""),
        )
        assertEquals(listOf("mine", "mine", "mine"), texts(same))
    }
}
