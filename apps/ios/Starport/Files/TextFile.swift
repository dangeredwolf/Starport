import Foundation

/// Text, and how it is written down in its file. What is saved is written the same way, so that
/// nothing changes but what the user changed.
nonisolated struct TextFile: Codable, Equatable, Sendable {
    var text: String
    /// The raw value of a `String.Encoding`.
    private var encoding: UInt
    private var mark = Data()
    /// Lines end like on Windows. While being edited, they end like everywhere else.
    private var hasReturns = false

    /// Beyond this, editing is no fun.
    static let limit = 5_000_000

    static let empty = TextFile(text: "", encoding: String.Encoding.utf8.rawValue)

    private init(text: String, encoding: UInt) {
        self.text = text
        self.encoding = encoding
    }

    init(_ data: Data) {
        let marks: [([UInt8], String.Encoding)] = [
            ([0xef, 0xbb, 0xbf], .utf8), ([0xff, 0xfe], .utf16LittleEndian), ([0xfe, 0xff], .utf16BigEndian),
        ]
        // What looks like a mark is part of the text if the rest is not encoded that way. The last one takes
        // anything.
        let candidates = marks.filter { data.starts(with: $0.0) } + [([], .utf8), ([], .windowsCP1252), ([], .isoLatin1)]
        let (text, mark, encoding) = candidates.lazy.compactMap { mark, encoding in
            let contents = Data(data.dropFirst(mark.count))
            // Some leave out what they do not understand.
            return String(data: contents, encoding: encoding)
                .flatMap { $0.data(using: encoding) == contents ? ($0, Data(mark), encoding) : nil }
        }.first!
        self.mark = mark
        self.encoding = encoding.rawValue
        // Swift takes these for one character, but bytes are what counts here.
        let lines = text.utf8.count { $0 == 10 }
        let returns = text.components(separatedBy: "\r\n").count - 1
        hasReturns = lines > 0 && lines == returns
        self.text = hasReturns ? text.replacingOccurrences(of: "\r\n", with: "\n") : text
    }

    /// `nil` if there is something in it that the encoding of the file has no room for.
    var data: Data? {
        let text = hasReturns
            ? text.replacingOccurrences(of: "\r\n", with: "\n").replacingOccurrences(of: "\n", with: "\r\n")
            : text
        return text.data(using: String.Encoding(rawValue: encoding)).map { mark + $0 }
    }

    mutating func useUTF8() {
        encoding = String.Encoding.utf8.rawValue
        mark = Data()
    }

    var encodingName: String { String.localizedName(of: String.Encoding(rawValue: encoding)) }
}
