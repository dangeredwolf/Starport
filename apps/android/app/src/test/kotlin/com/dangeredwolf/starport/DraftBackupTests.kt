package com.dangeredwolf.starport

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import javax.xml.xpath.XPathFactory
import org.junit.Assert.assertEquals
import org.junit.Test

class DraftBackupTests {
    @Test
    fun draftsStayOnThisDevice() {
        val parser = DocumentBuilderFactory.newInstance().newDocumentBuilder()
        val xpath = XPathFactory.newInstance().newXPath()
        val app = parser.parse(File("src/main/AndroidManifest.xml")).getElementsByTagName("application").item(0)
        val legacy = app.attributes.getNamedItem("android:fullBackupContent").nodeValue
        val modern = app.attributes.getNamedItem("android:dataExtractionRules").nodeValue

        fun checkRule(resource: String, section: String) {
            val rules = parser.parse(File("src/main/res/${resource.removePrefix("@")}.xml"))
            val exclusion = "/$section/exclude[@domain='file' and @path='Starport/Drafts']"
            assertEquals(section, "true", xpath.evaluate("boolean($exclusion)", rules))
        }
        checkRule(legacy, "full-backup-content")
        checkRule(modern, "data-extraction-rules/cloud-backup")
        checkRule(modern, "data-extraction-rules/device-transfer")
    }
}
