package com.dangeredwolf.starport

import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.LocalNetwork
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.SavedServer.Kind
import com.dangeredwolf.starport.model.ServerColor
import com.dangeredwolf.starport.model.ServerIcon
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.json
import com.dangeredwolf.starport.model.select
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

// Only what does without the core, which this computer does not have. The rest is in SharedModelTests.

class SavingTests {
    @Test
    fun namesThatAreNotTextSurvive() {
        val path = ServerPath(byteArrayOf('/'.code.toByte(), 0xff.toByte(), 0xe9.toByte()))
        assertEquals(path, ServerPath.decode(path.encoded))
        assertNotEquals(path, ServerPath(path.text))
    }

    @Test
    fun serversCanBeSavedAndRead() {
        val servers = Kind.entries.map { SavedServer(name = "Test", kind = it, host = "example.com", user = "me") }
        assertEquals(servers, json.decodeFromString<List<SavedServer>>(json.encodeToString(servers)))
        val withKey = servers.first().copy(sshKey = "key-1")
        assertEquals(withKey, json.decodeFromString<SavedServer>(json.encodeToString(withKey)))
    }

    @Test
    fun protectionIsSaved() {
        val open = SavedServer(host = "example.com")
        assertFalse(json.encodeToString(open).contains("requiresPresence"))
        val guarded = open.copy(requiresPresence = true)
        assertTrue(json.encodeToString(guarded).contains("\"requiresPresence\": true") ||
            json.encodeToString(guarded).contains("\"requiresPresence\":true"))
        assertEquals(guarded, json.decodeFromString<SavedServer>(json.encodeToString(guarded)))
        assertTrue(guarded.losesGuard(null) && guarded.losesGuard(open))
        assertFalse(open.losesGuard(null))
    }

    @Test
    fun serversKeepTheirIcon() {
        val usual = SavedServer(host = "example.com")
        assertFalse(json.encodeToString(usual).contains("icon"))
        for (icon in ServerIcon.entries) {
            val saved = json.encodeToString(usual.copy(icon = icon.id))
            assertEquals(icon, ServerIcon.of(json.decodeFromString<SavedServer>(saved).icon))
        }
        for (color in ServerColor.entries) {
            val saved = json.encodeToString(usual.copy(iconColor = color.id))
            assertEquals(color, ServerColor.of(json.decodeFromString<SavedServer>(saved).iconColor))
        }
        // From a newer version, or another app.
        val other = json.decodeFromString<SavedServer>(
            """{"host":"example.com","icon":"spaceship","iconColor":"ultraviolet"}""",
        )
        assertNull(ServerIcon.of(other.icon))
        assertNull(ServerColor.of(other.iconColor))
        assertTrue(json.encodeToString(other).contains("spaceship"))
        assertTrue(json.encodeToString(other).contains("ultraviolet"))
    }
}

class ContainmentTests {
    private fun isInside(path: String, folder: String) = ServerPath(path).isSurelyInside(ServerPath(folder))

    @Test
    fun foldersContainWhatIsBelowThem() {
        for (path in listOf("/a/b", "/a/b/", "/a/b/c", "/a/b/c/d", "/a/b/..c", "/a/b/c..", "/a/b/...", "/a/b/c\\d")) {
            assertTrue(path, isInside(path, "/a/b"))
            assertTrue(path, isInside(path, "/"))
        }
        assertTrue(isInside("/", "/"))
    }

    @Test
    fun othersAreElsewhere() {
        for (path in listOf("/", "/a", "/a/bc", "/a/c", "/x/b/c", "a/b/c", ".", "..")) assertFalse(path, isInside(path, "/a/b"))
        assertFalse(isInside("a", "/"))
    }

    @Test
    fun nothingLeadsOutOfAFolder() {
        val ways = listOf(
            "/a/b/..", "/a/b/../", "/a/b/../c", "/a/b/../../../etc/passwd", "/a/b/c/../../d", "/a/b//../c", "/a/b/./../c",
            "/a/b/..\\c", "/a/b/c\\..\\..\\d", "/a/b/..\u0000", "/a/b/..\u0000/c",
        )
        for (path in ways) assertFalse(path, isInside(path, "/a/b"))
    }

    @Test
    fun startFoldersMayBeTypedInOddWays() {
        assertTrue(isInside("/home/me/../other/file", "/home/me/../other"))
        assertTrue(isInside("/home/me/..", "/home/me/.."))
        assertFalse(isInside("/home/me/../other/../me", "/home/me/../other"))
    }
}

class SelectionTests {
    private val path = ServerPath("/bucket/photos")
    private val file = item(EntryKind.FILE)
    private val folder = item(EntryKind.DIRECTORY)
    private val link = item(EntryKind.SYMLINK)
    private val other = FileItem(ServerPath("/bucket/other"), "other", EntryKind.FILE)

    private fun item(kind: EntryKind) = FileItem(path, "photos", kind)

    @Test
    fun filesAndFoldersOfTheSameNameAreToldApart() {
        for (items in listOf(listOf(other, file, folder), listOf(other, folder, file))) {
            assertEquals(file, items.select(path, isFolder = false))
            assertEquals(folder, items.select(path, isFolder = true))
        }
    }

    @Test
    fun oneIsNotTakenForTheOther() {
        assertNull(listOf(other, folder).select(path, isFolder = false))
        assertNull(listOf(other, file).select(path, isFolder = true))
        assertNull(listOf(other).select(path, isFolder = false))
    }

    @Test
    fun linksCanBeEitherAndStayLinks() {
        for (isFolder in listOf(false, true)) assertEquals(link, listOf(other, link).select(path, isFolder))
        for (items in listOf(listOf(link, file, folder), listOf(folder, file, link))) {
            assertEquals(file, items.select(path, isFolder = false))
            assertEquals(folder, items.select(path, isFolder = true))
        }
    }

    @Test
    fun whatIsNeitherFileNorFolderIsFoundAsAFile() {
        val pipe = item(EntryKind.OTHER)
        assertEquals(pipe, listOf(pipe).select(path, isFolder = false))
        assertNull(listOf(pipe).select(path, isFolder = true))
    }
}

class LocalNetworkTests {
    @Test
    fun theseAreNearby() {
        for (host in listOf("192.168.1.4", "10.0.0.1", "172.20.1.1", "100.100.1.1", "fd00::1", "fe80::1", "nas", "NAS.local", "pi.lan.")) {
            assertTrue(host, LocalNetwork.looksLocal(host))
        }
    }

    @Test
    fun theseAreNot() {
        for (host in listOf("example.com", "1.1.1.1", "100.10.1.1", "2606:4700::1111", "localhost", "127.0.0.1", "local.example.com")) {
            assertFalse(host, LocalNetwork.looksLocal(host))
        }
    }
}
