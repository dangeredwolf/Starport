import Foundation
import Testing

@testable import Starport

struct LocalizationTests {
    /// These come from the string catalog. Without it, everything is plural.
    @Test func oneIsNotMany() {
        #expect(Words.items(1) == "1 item" && Words.items(2) == "2 items")
        #expect(Words.files(1) == "1 file" && Words.files(0) == "0 files")
        #expect(Words.folders(1) == "1 folder" && Words.folders(0) == "0 folders")
        #expect(Words.notOpened(1) == "1 folder couldn't be opened and is not included.")
        #expect(Words.withoutSize(1) == "The server doesn't say how large 1 file is.")
        #expect(Words.problems("it is full", count: 1) == "it is full")
        #expect(Words.problems("it is full", count: 2) == "it is full (and 1 more problem)")
        #expect(Words.problems("it is full", count: 3) == "it is full (and 2 more problems)")
    }

    @Test func thingsAreNamedOrCounted() {
        #expect(Words.nameOrCount(["a.txt"]) == "“a.txt”")
        #expect(Words.nameOrCount(["a.txt", "b.txt"]) == "2 items")
    }
}
