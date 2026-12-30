package com.dangeredwolf.starport

import androidx.test.platform.app.InstrumentationRegistry
import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.core.Scheme
import com.dangeredwolf.starport.core.SecretPurpose
import com.dangeredwolf.starport.core.ServerAddress
import com.dangeredwolf.starport.core.TrustQuestion
import com.dangeredwolf.starport.core.parseAddress
import com.dangeredwolf.starport.edits.TextFormat
import com.dangeredwolf.starport.model.Change
import com.dangeredwolf.starport.model.Dialogs
import com.dangeredwolf.starport.model.QuestionCenter
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.SavedServer.Kind
import com.dangeredwolf.starport.model.ServerDraft
import com.dangeredwolf.starport.model.ServerList
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.SilentDialogs
import com.dangeredwolf.starport.model.Subject
import com.dangeredwolf.starport.model.Vault
import com.dangeredwolf.starport.model.app
import com.dangeredwolf.starport.model.key
import java.io.File
import java.util.UUID
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.intOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

// What is made of the rules that all apps have in common.

/** What every app is tested with, see `tests` at the top of the repository. */
private fun sharedCases(name: String): List<Map<String, JsonPrimitive>> {
    val text = InstrumentationRegistry.getInstrumentation().context.assets.open(name).use { it.reader().readText() }
    return (Json.parseToJsonElement(text) as JsonArray).map { case -> case.jsonObject.mapValues { it.value.jsonPrimitive } }
}

/** Not on this computer, as Android has encodings of its own. */
class TextTests {
    @Test
    fun textsAreWrittenTheWayTheyWere() {
        for (case in sharedCases("texts.json")) {
            fun text(name: String) = case[name]?.contentOrNull
            fun bytes(name: String) = text(name)?.replace(" ", "")
            val what = text("what")
            val original = bytes("bytes")!!.hexToByteArray()
            val (text, format) = TextFormat.decode(original)
            assertEquals(what, text("text"), text)
            assertEquals(what, original.toHexString(), format.encode(text)?.toHexString())
            val edited = text("edited")!!
            assertEquals(what, bytes("saved"), format.encode(edited)?.toHexString())
            bytes("utf8")?.let { assertEquals(what, it, format.asUtf8().encode(edited)?.toHexString()) }
        }
    }
}

class SecretTests {
    private val host = UUID.randomUUID().toString()
    private fun purpose(scheme: Scheme) = SecretPurpose.Password("me", host, 21u, scheme)

    @Test
    fun everyKindOfFtpHasPasswordsOfItsOwn() {
        val vault = Vault(InstrumentationRegistry.getInstrumentation().targetContext)
        val all = listOf(Scheme.FTP_TLS, Scheme.FTP_IMPLICIT_TLS, Scheme.FTP_UNENCRYPTED)
        // From when all of them went by the same name.
        val old = "password ftp://me@$host:21"
        try {
            vault[old] = "old"
            for (scheme in all) assertNull(vault[purpose(scheme).key])
            vault[purpose(Scheme.FTP_TLS).key] = "explicit"
            assertNull(vault[purpose(Scheme.FTP_UNENCRYPTED).key])
            assertNull(vault[purpose(Scheme.FTP_IMPLICIT_TLS).key])
            vault[purpose(Scheme.FTP_IMPLICIT_TLS).key] = "implicit"
            vault[purpose(Scheme.FTP_UNENCRYPTED).key] = "plain"
            assertEquals(listOf("explicit", "implicit", "plain"), all.map { vault[purpose(it).key] })
        } finally {
            (all.map { purpose(it).key } + old).forEach { vault[it] = null }
        }
    }

    @Test
    fun whatWasSavedIsStillFound() {
        assertEquals("password ssh://me@$host:21", purpose(Scheme.SFTP).key)
        assertEquals("password s3://me@$host:21", purpose(Scheme.S3).key)
        assertEquals("password smb://me@$host:21", purpose(Scheme.SMB).key)
        assertNotEquals(purpose(Scheme.S3).key, purpose(Scheme.S3_UNENCRYPTED).key)
        assertNotEquals(purpose(Scheme.SMB).key, purpose(Scheme.SMB_UNENCRYPTED).key)
        assertNotEquals(purpose(Scheme.WEBDAV).key, purpose(Scheme.WEBDAV_UNENCRYPTED).key)
        assertEquals("passphrase 1", SecretPurpose.HeldKey("1").key)
    }
}

class PresenceTests {
    private class Answers(vararg presence: Presence) : Dialogs by SilentDialogs {
        val left = presence.toMutableList()
        override suspend fun confirmPresence(server: SavedServer, isConnecting: Boolean) = left.removeAt(0)
    }

    @Test
    fun nobodyElseCanTakeAwayTheProtection(): Unit = runBlocking {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val folder = File(context.cacheDir, UUID.randomUUID().toString()).apply { mkdirs() }
        try {
            val list = ServerList(folder)
            val open = SavedServer(host = "example.com", user = "me")
            val guarded = open.copy(requiresPresence = true)
            suspend fun mayChange(to: SavedServer?, vararg presence: Presence): Boolean {
                val answers = Answers(*presence)
                return list.mayChange(open.id, to, answers).also { assertTrue(answers.left.isEmpty()) }
            }
            assertTrue("it is new", mayChange(guarded))
            list.save(open)
            assertTrue(runCatching { mayChange(guarded, Presence.UNAVAILABLE) }.isFailure)
            assertFalse(mayChange(guarded, Presence.DECLINED))
            assertTrue(mayChange(guarded, Presence.CONFIRMED))
            list.save(guarded)
            assertEquals(listOf(guarded), ServerList(folder).servers.value)
            assertTrue("nothing is lost", mayChange(guarded.copy(name = "Other")))
            for (change in listOf(null, open, guarded.copy(host = "example.org"))) {
                assertFalse(mayChange(change, Presence.DECLINED))
            }
            assertTrue("there must be a way out", mayChange(null, Presence.UNAVAILABLE))
            assertTrue(SavedServer(host = "Example.com", user = "me").serverAddress.needsPresence(list.known))
        } finally {
            folder.deleteRecursively()
        }
    }
}

class PathTests {
    @Test
    fun deletingAnS3FolderKeepsTheSameNamedFileAndViceVersa() {
        val server = SavedServer(kind = Kind.S3, host = "example.com")
        val path = ServerPath("/bucket/a")
        val file = Change.Gone(server, path, isFolder = false)
        val folder = Change.Gone(server, path, isFolder = true)
        assertTrue(file.removesFile(path))
        assertFalse(file.removesFile(path.child("b")))
        assertFalse(folder.removesFile(path))
        assertTrue(folder.removesFile(path.child("b")))
        assertFalse(folder.removesFile(ServerPath("/bucket/ab")))
    }

    @Test
    fun movingAnS3FolderKeepsTheSameNamedFileAndViceVersa() {
        val server = SavedServer(kind = Kind.S3, host = "example.com")
        val (path, new) = ServerPath("/bucket/a") to ServerPath("/bucket/new")
        val file = Change.Moved(server, path, new, isFolder = false)
        val folder = Change.Moved(server, path, new, isFolder = true)
        assertEquals(new, file.newPlace(path))
        assertNull(file.newPlace(path.child("b")))
        assertNull(folder.newPlace(path))
        assertEquals(new.child("b"), folder.newPlace(path.child("b")))
        // Elsewhere there is only one of them, and a link may lead to a folder.
        val link = Change.Moved(server.copy(kind = Kind.SFTP), path, new, isFolder = false)
        assertEquals(new.child("b"), link.newPlace(path.child("b")))
    }

    @Test
    fun pathsKnowWhereTheyAre() {
        val path = ServerPath("/var/www/index.html")
        assertEquals("index.html", path.displayName)
        assertEquals(ServerPath("/var/www"), path.parent)
        assertEquals(listOf("/", "/var", "/var/www", "/var/www/index.html"), path.ancestry.map { it.text })
        assertTrue(path.isInside(ServerPath("/var")))
        assertTrue(path.isInside(ServerPath.root))
        assertFalse(ServerPath("/variable").isInside(ServerPath("/var")))
        assertEquals("/a", ServerPath.root.child("a").text)
    }

    @Test
    fun pathsMoveAlongWithTheirFolder() {
        val file = ServerPath("/old/a/b.txt")
        assertEquals(ServerPath("/new/a/b.txt"), file.moved(ServerPath("/old"), ServerPath("/new")))
        assertEquals(ServerPath("/c.txt"), file.moved(file, ServerPath("/c.txt")))
        assertNull(file.moved(ServerPath("/ol"), ServerPath("/new")))
    }
}

class AddressTests {
    @Test
    fun addressesLeadBack() {
        val server = SavedServer(host = "example.com", port = 2222, user = "me@work")
        val address = server.address(ServerPath("/a b/100%/ü+?#"))
        assertEquals("sftp://me%40work@example.com:2222/a%20b/100%25/%C3%BC+%3F%23", address)
        val back = SavedServer.from(address)!!
        assertTrue(back.isSameConnection(server))
        assertEquals("/a b/100%/ü+?#", back.folder)
    }

    /** The same as for every other app, see tests/addresses.json. */
    @Test
    fun addressesMeanTheSameEverywhere() {
        for (parts in sharedCases("addresses.json")) {
            val address = parts.getValue("text").content
            val scheme = parts["scheme"]?.contentOrNull
            if (scheme == null) {
                assertNull(address, parseAddress(address))
                assertNull(address, SavedServer.from(address))
                continue
            }
            val expected = ServerAddress(
                Scheme.valueOf(scheme.uppercase().replace('-', '_')), parts.getValue("host").content,
                parts["port"]?.intOrNull?.toUShort(), parts["user"]?.contentOrNull.orEmpty(), null,
                parts["folder"]?.contentOrNull.orEmpty(), null,
            )
            assertEquals(address, expected, parseAddress(address))
            assertEquals(parts["written"]?.contentOrNull ?: address, expected.text())
            val server = SavedServer.from(address)!!
            assertEquals(
                address, listOf(expected.scheme, expected.host, expected.port?.toInt(), expected.user, expected.folder),
                listOf(server.kind.scheme, server.host, server.port, server.user, server.folder),
            )
        }
    }

    @Test
    fun addressesLeadToSavedServers() {
        val servers = InstrumentationRegistry.getInstrumentation().targetContext.app.servers
        val host = "${UUID.randomUUID()}.example.com"
        val saved = SavedServer(name = "Web", kind = Kind.FTP_TLS, host = host, user = "me", iconColor = "teal")
        servers.save(saved)
        try {
            val found = servers.serverFor("ftp://${host.uppercase()}:21/www")!!
            assertEquals("teal", found.iconColor)
            assertEquals(listOf(saved.id, "me", "/www"), found.run { listOf(id, user, folder) })
            assertNotEquals(saved.id, servers.serverFor("ftps://$host:21")?.id)
        } finally {
            servers.remove(saved.id)
        }
    }

    @Test
    fun pinsDoNotFollowFilesOfTheSameName() {
        val servers = InstrumentationRegistry.getInstrumentation().targetContext.app.servers
        val server = SavedServer(name = "Web", kind = Kind.S3, host = "${UUID.randomUUID()}.example.com", user = "me")
        val (folder, new) = ServerPath("/bucket/photos") to ServerPath("/bucket/new")
        try {
            servers.pin(server, folder)
            servers.follow(Change.Moved(server, folder, new, isFolder = false))
            assertEquals(listOf(folder), servers.pinned.value[server.id])
            servers.follow(Change.Moved(server, folder, new, isFolder = true))
            assertEquals(listOf(new), servers.pinned.value[server.id])
        } finally {
            servers.remove(server.id)
        }
    }

    @Test
    fun foldersArePinnedToTheirServer() {
        val servers = InstrumentationRegistry.getInstrumentation().targetContext.app.servers
        val server = SavedServer(name = "Web", kind = Kind.FTP_TLS, host = "${UUID.randomUUID()}.example.com", user = "me")
        val folder = ServerPath("/www/site")
        try {
            // There has to be a server to pin it to.
            servers.pin(server, folder)
            servers.pin(server, folder)
            assertEquals(server, servers[server.id])
            assertEquals(listOf(folder), servers.pinned.value[server.id])

            // It goes along with a folder around it.
            servers.follow(Change.Moved(server, ServerPath("/www"), ServerPath("/public"), isFolder = true))
            assertEquals(listOf(ServerPath("/public/site")), servers.pinned.value[server.id])
            assertTrue(servers.isPinned(server, ServerPath("/public/site")))

            servers.unpin(server, ServerPath("/public/site"))
            assertEquals(emptyList<ServerPath>(), servers.pinned.value[server.id])

            servers.pin(server, folder)
        } finally {
            servers.remove(server.id)
        }
        assertFalse(servers.isPinned(server, folder))
    }
}

class ServerDraftTests {
    @Test
    fun pastedAddressesFillInEverything() {
        val draft = ServerDraft().withHost("sftp://me@example.com:2222/srv")
        assertEquals(listOf("example.com", "2222", "me", "/srv"), draft.run { listOf(host, port, user, folder) })
        assertTrue(draft.isComplete)
    }

    @Test
    fun typedAddressesAreLeftAloneUntilTheyAreFinished() {
        val address = "sftp://me@example.com/srv"
        val typed = address.indices.fold(ServerDraft()) { draft, end -> draft.withHost(address.take(end + 1)) }
        assertEquals(address, typed.host)
        assertTrue(typed.isComplete)
        assertEquals(listOf("example.com", "me", "/srv"), typed.server.run { listOf(host, user, folder) })
        assertEquals("example.com", typed.takenApart().host)
    }

    @Test
    fun endpointsMayBeWebAddresses() {
        val draft = ServerDraft().with(ServerDraft.Family.S3).copy(user = "key").withHost("https://minio.example.com:9000")
        assertEquals(listOf("minio.example.com", "9000", "key"), draft.run { listOf(host, port, user) })
        val webdav = ServerDraft().with(ServerDraft.Family.WEBDAV).withHost("http://nas:5005/files")
        assertEquals(Kind.WEBDAV_UNENCRYPTED, webdav.kind)
        assertEquals(listOf("nas", "5005", "/files"), webdav.run { listOf(host, port, folder) })
        // This one is most likely a mistake.
        val other = ServerDraft().withHost("https://example.com")
        assertEquals(Kind.SFTP, other.kind)
        assertFalse(other.isComplete)
    }

    @Test
    fun someThingsHaveToBeKnown() {
        val draft = ServerDraft().copy(host = "example.com")
        assertFalse("Nobody is logged in to a phone", draft.isComplete)
        assertTrue(draft.copy(user = "me").isComplete)
        assertFalse(draft.copy(user = "me", port = "0").isComplete)
        assertFalse(draft.copy(user = "me", port = "x").isComplete)
        assertFalse(draft.copy(user = "me", host = "-oProxyCommand=x").isComplete)
        assertTrue(draft.with(ServerDraft.Family.FTP).isComplete)
        assertEquals(SavedServer.AMAZON, ServerDraft().with(ServerDraft.Family.S3).server.host)
    }

    @Test
    fun aKeyCanBeChosen() {
        val draft = ServerDraft(SavedServer(host = "example.com", user = "me", sshKey = "key-1"))
        assertTrue(draft.note, "this SSH key" in draft.note)
        assertEquals("key-1", draft.withHost("sftp://me@example.org").server.sshKey)
        assertEquals(null, draft.with(ServerDraft.Family.FTP).server.sshKey)
        assertFalse(draft.server.isSameConnection(draft.copy(sshKey = null).server))
    }

    @Test
    fun editingKeepsTheIdentity() {
        val server = SavedServer(name = "Mine", host = "example.com", user = "me")
        val edited = ServerDraft(server).withHost("sftp://you@example.org").server
        assertEquals(listOf(server.id, "Mine", "you"), edited.run { listOf(id, name, user) })
    }

    @Test
    fun serversCanBeRearranged() {
        val folder = File(InstrumentationRegistry.getInstrumentation().targetContext.cacheDir, "order").apply { mkdirs() }
        try {
            val list = ServerList(folder)
            val servers = listOf("a", "b", "c").map { SavedServer(host = it) }
            servers.forEach(list::save)
            for ((index, expected) in listOf(1 to "bac", 2 to "bca", 0 to "abc", 9 to "bca", -1 to "abc")) {
                list.move(servers[0].id, index)
                assertEquals(expected, list.servers.value.joinToString("") { it.host })
                assertEquals(list.servers.value, ServerList(folder).servers.value)
            }
            list.move("not saved", 0)
            assertEquals(servers, list.servers.value)
        } finally {
            folder.deleteRecursively()
        }
    }

    @Test
    fun serversRememberTheWayThere() {
        val folder = File(InstrumentationRegistry.getInstrumentation().targetContext.cacheDir, "way").apply { mkdirs() }
        try {
            val list = ServerList(folder)
            val bastion = SavedServer(name = "Bastion", host = "bastion.example.com", user = "me")
            list.save(bastion)
            assertFalse("through" in File(folder, "Servers.json").readText())
            val direct = ServerDraft(SavedServer(host = "db.internal", user = "me"), list)
            assertTrue(direct.isComplete && direct.server.through.isEmpty())
            val other = direct.copy(jumps = direct.jumps.copy(selected = direct.jumps.titles.lastIndex))
            assertFalse("it must not look like a direct connection", other.isComplete)
            val typed = other.copy(jumps = other.jumps.copy(typed = "me@gate:2222"))
            assertEquals("gate → db.internal", list.route(typed.server))
            assertEquals("gate", list.entrance(typed.server))
            val inner = direct.copy(
                jumps = direct.jumps.copy(selected = direct.jumps.titles.indexOf("Bastion")),
            ).server
            assertEquals("Bastion → db.internal", list.route(inner))
            assertEquals("bastion.example.com", list.entrance(inner))
            list.save(inner)
            assertEquals(list.servers.value, ServerList(folder).servers.value)
            assertNull("its bastion is not there", ServerList(File(folder, "empty")).entrance(inner))
            assertEquals(inner.through, list.serverFor("sftp://db.internal/srv")!!.through)
            val question = QuestionCenter.question(
                TrustQuestion.UnknownHost("gate", "ssh-ed25519", "SHA256:abc", emptyList()), Subject(bastion, inner),
            )
            assertTrue("Bastion" in question.title && "db.internal" in question.message)
        } finally {
            folder.deleteRecursively()
        }
    }
}
