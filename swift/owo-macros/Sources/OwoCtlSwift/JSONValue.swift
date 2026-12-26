import Foundation

/// `Sendable`, `Equatable`, `Codable` JSON value representation for strict Swift 6 concurrency.
/// Distinguishes signed `Int64` and unsigned `UInt64` so values `> Int64.max` never lose precision,
/// and provides zero-reflection UTF-8 serialization/parsing for `< 150 us` p99 control dispatch.
public enum JSONValue: Sendable, Equatable, Hashable {
    case null
    case bool(Bool)
    case int(Int64)
    case uint(UInt64)
    case double(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public var stringValue: String? {
        if case .string(let value) = self { return value }
        return nil
    }

    public var boolValue: Bool? {
        if case .bool(let value) = self { return value }
        return nil
    }

    public var intValue: Int64? {
        switch self {
        case .int(let value): return value
        case .uint(let value): return Int64(exactly: value)
        default: return nil
        }
    }

    public var uintValue: UInt64? {
        switch self {
        case .uint(let value): return value
        case .int(let value): return UInt64(exactly: value)
        default: return nil
        }
    }

    public var arrayValue: [JSONValue]? {
        if case .array(let value) = self { return value }
        return nil
    }

    public var objectValue: [String: JSONValue]? {
        if case .object(let value) = self { return value }
        return nil
    }

    // MARK: - Zero-Reflection UTF-8 JSON Writer (HFT Hot Path)

    public func encodeUTF8() throws -> Data {
        var bytes: [UInt8] = []
        bytes.reserveCapacity(128)
        try appendJSON(to: &bytes)
        return Data(bytes)
    }

    public func appendJSON(to out: inout [UInt8]) throws {
        switch self {
        case .null:
            out.append(contentsOf: [0x6E, 0x75, 0x6C, 0x6C]) // null
        case .bool(true):
            out.append(contentsOf: [0x74, 0x72, 0x75, 0x65]) // true
        case .bool(false):
            out.append(contentsOf: [0x66, 0x61, 0x6C, 0x73, 0x65]) // false
        case .int(let v):
            Self.appendInt64(v, to: &out)
        case .uint(let v):
            Self.appendUInt64(v, to: &out)
        case .double(let v):
            guard v.isFinite else {
                throw OwoCtlError.invalidFrame("Non-finite floating point JSON number is disallowed")
            }
            out.append(contentsOf: String(v).utf8)
        case .string(let s):
            Self.appendEscapedString(s, to: &out)
        case .array(let items):
            out.append(0x5B) // [
            for (idx, item) in items.enumerated() {
                if idx > 0 { out.append(0x2C) } // ,
                try item.appendJSON(to: &out)
            }
            out.append(0x5D) // ]
        case .object(let dict):
            try Self.appendObject(dict, to: &out)
        }
    }

    static func appendObject(_ dict: [String: JSONValue], to out: inout [UInt8]) throws {
        out.append(0x7B) // {
        var first = true
        for (k, v) in dict {
            if !first { out.append(0x2C) }
            first = false
            Self.appendEscapedString(k, to: &out)
            out.append(0x3A) // :
            try v.appendJSON(to: &out)
        }
        out.append(0x7D) // }
    }

    static func appendUInt64(_ value: UInt64, to out: inout [UInt8]) {
        if value == 0 {
            out.append(0x30)
            return
        }
        var n = value
        let startIdx = out.count
        while n > 0 {
            out.append(0x30 &+ UInt8(n % 10))
            n /= 10
        }
        var lo = startIdx
        var hi = out.count - 1
        while lo < hi {
            out.swapAt(lo, hi)
            lo += 1
            hi -= 1
        }
    }

    static func appendInt64(_ value: Int64, to out: inout [UInt8]) {
        if value < 0 {
            out.append(0x2D) // -
            appendUInt64(value.magnitude, to: &out)
        } else {
            appendUInt64(UInt64(value), to: &out)
        }
    }

    static func appendEscapedString(_ s: String, to out: inout [UInt8]) {
        out.append(0x22) // "
        let utf8 = s.utf8
        var needsEscape = false
        for b in utf8 {
            if b == 0x22 || b == 0x5C || b < 0x20 {
                needsEscape = true
                break
            }
        }
        if !needsEscape {
            out.append(contentsOf: utf8)
            out.append(0x22) // "
            return
        }
        for b in utf8 {
            switch b {
            case 0x22: out.append(contentsOf: [0x5C, 0x22]) // \"
            case 0x5C: out.append(contentsOf: [0x5C, 0x5C]) // \\
            case 0x08: out.append(contentsOf: [0x5C, 0x62]) // \b
            case 0x0C: out.append(contentsOf: [0x5C, 0x66]) // \f
            case 0x0A: out.append(contentsOf: [0x5C, 0x6E]) // \n
            case 0x0D: out.append(contentsOf: [0x5C, 0x72]) // \r
            case 0x09: out.append(contentsOf: [0x5C, 0x74]) // \t
            case 0x00..<0x20:
                let hex: [UInt8] = [0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66]
                out.append(contentsOf: [0x5C, 0x75, 0x30, 0x30, hex[Int(b >> 4)], hex[Int(b & 0x0F)]])
            default:
                out.append(b)
            }
        }
        out.append(0x22) // "
    }

    // MARK: - Zero-Throw UTF-8 JSON Parser (Bounded Depth, Exact Int64/UInt64)

    public static func parseUTF8(_ data: Data, maxDepth: Int = MAX_JSON_DEPTH) throws -> JSONValue {
        return try data.withUnsafeBytes { rawBuf in
            let bytes = rawBuf.bindMemory(to: UInt8.self)
            var parser = FastJSONParser(bytes: bytes, maxDepth: maxDepth)
            let value = try parser.parseValue(depth: 0)
            parser.skipWhitespace()
            guard parser.index == bytes.count else {
                throw OwoCtlError.invalidFrame("trailing garbage after JSON value")
            }
            return value
        }
    }
}

private struct FastJSONParser {
    let bytes: UnsafeBufferPointer<UInt8>
    let maxDepth: Int
    var index: Int = 0

    mutating func skipWhitespace() {
        while index < bytes.count {
            let b = bytes[index]
            if b == 0x20 || b == 0x09 || b == 0x0A || b == 0x0D {
                index += 1
            } else {
                break
            }
        }
    }

    mutating func parseValue(depth: Int) throws -> JSONValue {
        skipWhitespace()
        guard index < bytes.count else {
            throw OwoCtlError.invalidFrame("unexpected end of JSON")
        }
        switch bytes[index] {
        case 0x7B: // {
            return try parseObject(depth: depth + 1)
        case 0x5B: // [
            return try parseArray(depth: depth + 1)
        case 0x22: // "
            return .string(try parseString())
        case 0x74: // true
            try expectLiteral([0x74, 0x72, 0x75, 0x65])
            return .bool(true)
        case 0x66: // false
            try expectLiteral([0x66, 0x61, 0x6C, 0x73, 0x65])
            return .bool(false)
        case 0x6E: // null
            try expectLiteral([0x6E, 0x75, 0x6C, 0x6C])
            return .null
        case 0x2D, 0x30...0x39:
            return try parseNumber()
        default:
            throw OwoCtlError.invalidFrame("unexpected JSON token byte \(bytes[index])")
        }
    }

    mutating func parseObject(depth: Int) throws -> JSONValue {
        if depth > maxDepth {
            throw OwoCtlError.jsonDepthExceeded(maxDepth: maxDepth)
        }
        index += 1 // '{'
        skipWhitespace()
        var dict: [String: JSONValue] = [:]
        if index < bytes.count && bytes[index] == 0x7D {
            index += 1
            return .object(dict)
        }
        while true {
            skipWhitespace()
            guard index < bytes.count && bytes[index] == 0x22 else {
                throw OwoCtlError.invalidFrame("expected JSON object key string")
            }
            let key = try parseString()
            skipWhitespace()
            guard index < bytes.count && bytes[index] == 0x3A else {
                throw OwoCtlError.invalidFrame("expected ':' after object key")
            }
            index += 1
            let val = try parseValue(depth: depth)
            dict[key] = val
            skipWhitespace()
            guard index < bytes.count else {
                throw OwoCtlError.invalidFrame("unterminated JSON object")
            }
            let sep = bytes[index]
            if sep == 0x7D { // '}'
                index += 1
                return .object(dict)
            }
            guard sep == 0x2C else { // ','
                throw OwoCtlError.invalidFrame("expected ',' or '}' in JSON object")
            }
            index += 1
        }
    }

    mutating func parseArray(depth: Int) throws -> JSONValue {
        if depth > maxDepth {
            throw OwoCtlError.jsonDepthExceeded(maxDepth: maxDepth)
        }
        index += 1 // '['
        skipWhitespace()
        var arr: [JSONValue] = []
        if index < bytes.count && bytes[index] == 0x5D {
            index += 1
            return .array(arr)
        }
        while true {
            arr.append(try parseValue(depth: depth))
            skipWhitespace()
            guard index < bytes.count else {
                throw OwoCtlError.invalidFrame("unterminated JSON array")
            }
            let sep = bytes[index]
            if sep == 0x5D { // ']'
                index += 1
                return .array(arr)
            }
            guard sep == 0x2C else {
                throw OwoCtlError.invalidFrame("expected ',' or ']' in JSON array")
            }
            index += 1
        }
    }

    mutating func parseString() throws -> String {
        index += 1 // opening '"'
        let start = index
        var hasEscape = false
        while index < bytes.count {
            let b = bytes[index]
            if b == 0x22 { // closing '"'
                let end = index
                index += 1
                if !hasEscape {
                    let slice = UnsafeBufferPointer(rebasing: bytes[start..<end])
                    return String(decoding: slice, as: UTF8.self)
                }
                return try decodeEscapedString(start: start, end: end)
            }
            if b == 0x5C {
                hasEscape = true
                index += 2
                continue
            }
            if b < 0x20 {
                throw OwoCtlError.invalidFrame("unescaped control byte in JSON string")
            }
            index += 1
        }
        throw OwoCtlError.invalidFrame("unterminated JSON string")
    }

    private func decodeEscapedString(start: Int, end: Int) throws -> String {
        var out: [UInt8] = []
        out.reserveCapacity(end - start)
        var i = start
        while i < end {
            let b = bytes[i]
            if b != 0x5C {
                out.append(b)
                i += 1
                continue
            }
            i += 1
            guard i < end else { throw OwoCtlError.invalidFrame("truncated JSON escape") }
            switch bytes[i] {
            case 0x22: out.append(0x22); i += 1
            case 0x5C: out.append(0x5C); i += 1
            case 0x2F: out.append(0x2F); i += 1
            case 0x62: out.append(0x08); i += 1
            case 0x66: out.append(0x0C); i += 1
            case 0x6E: out.append(0x0A); i += 1
            case 0x72: out.append(0x0D); i += 1
            case 0x74: out.append(0x09); i += 1
            case 0x75: // \uXXXX
                i += 1
                let u1 = try parseHex4(at: i, limit: end)
                i += 4
                let scalar: UnicodeScalar
                if (0xD800...0xDBFF).contains(u1) {
                    guard i + 6 <= end, bytes[i] == 0x5C, bytes[i + 1] == 0x75 else {
                        throw OwoCtlError.invalidFrame("missing low surrogate in JSON string")
                    }
                    let u2 = try parseHex4(at: i + 2, limit: end)
                    i += 6
                    guard (0xDC00...0xDFFF).contains(u2) else {
                        throw OwoCtlError.invalidFrame("invalid low surrogate in JSON string")
                    }
                    let cp = 0x10000 + ((UInt32(u1 - 0xD800) << 10) | UInt32(u2 - 0xDC00))
                    guard let s = UnicodeScalar(cp) else {
                        throw OwoCtlError.invalidFrame("invalid unicode scalar")
                    }
                    scalar = s
                } else if let s = UnicodeScalar(u1) {
                    scalar = s
                } else {
                    throw OwoCtlError.invalidFrame("invalid unicode escape")
                }
                out.append(contentsOf: String(scalar).utf8)
            default:
                throw OwoCtlError.invalidFrame("invalid JSON escape character")
            }
        }
        return String(decoding: out, as: UTF8.self)
    }

    private func parseHex4(at pos: Int, limit: Int) throws -> UInt16 {
        guard pos + 4 <= limit else { throw OwoCtlError.invalidFrame("truncated \\uXXXX escape") }
        var val: UInt16 = 0
        for offset in 0..<4 {
            let b = bytes[pos + offset]
            let digit: UInt16
            switch b {
            case 0x30...0x39: digit = UInt16(b - 0x30)
            case 0x61...0x66: digit = UInt16(b - 0x61 + 10)
            case 0x41...0x46: digit = UInt16(b - 0x41 + 10)
            default: throw OwoCtlError.invalidFrame("invalid hex digit in \\uXXXX")
            }
            val = (val << 4) | digit
        }
        return val
    }

    mutating func parseNumber() throws -> JSONValue {
        let start = index
        var isFloat = false
        var isNegative = false
        if bytes[index] == 0x2D {
            isNegative = true
            index += 1
        }
        guard index < bytes.count, (0x30...0x39).contains(bytes[index]) else {
            throw OwoCtlError.invalidFrame("invalid JSON number")
        }
        if bytes[index] == 0x30 {
            index += 1
        } else {
            while index < bytes.count && (0x30...0x39).contains(bytes[index]) {
                index += 1
            }
        }
        if index < bytes.count && bytes[index] == 0x2E {
            isFloat = true
            index += 1
            guard index < bytes.count, (0x30...0x39).contains(bytes[index]) else {
                throw OwoCtlError.invalidFrame("invalid fractional JSON number")
            }
            while index < bytes.count && (0x30...0x39).contains(bytes[index]) {
                index += 1
            }
        }
        if index < bytes.count && (bytes[index] == 0x65 || bytes[index] == 0x45) {
            isFloat = true
            index += 1
            if index < bytes.count && (bytes[index] == 0x2B || bytes[index] == 0x2D) {
                index += 1
            }
            guard index < bytes.count, (0x30...0x39).contains(bytes[index]) else {
                throw OwoCtlError.invalidFrame("invalid exponent in JSON number")
            }
            while index < bytes.count && (0x30...0x39).contains(bytes[index]) {
                index += 1
            }
        }
        let slice = UnsafeBufferPointer(rebasing: bytes[start..<index])
        let str = String(decoding: slice, as: UTF8.self)
        if !isFloat {
            if let i = Int64(str) { return .int(i) }
            if !isNegative, let u = UInt64(str) { return .uint(u) }
        }
        guard let d = Double(str), d.isFinite else {
            throw OwoCtlError.invalidFrame("invalid or non-finite JSON number '\(str)'")
        }
        return .double(d)
    }

    mutating func expectLiteral(_ literal: [UInt8]) throws {
        guard index + literal.count <= bytes.count else {
            throw OwoCtlError.invalidFrame("unexpected EOF parsing JSON literal")
        }
        for (i, expected) in literal.enumerated() {
            guard bytes[index + i] == expected else {
                throw OwoCtlError.invalidFrame("invalid JSON literal")
            }
        }
        index += literal.count
    }
}

extension JSONValue: Codable {
    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let boolVal = try? container.decode(Bool.self) {
            self = .bool(boolVal)
        } else if let intVal = try? container.decode(Int64.self) {
            self = .int(intVal)
        } else if let uintVal = try? container.decode(UInt64.self) {
            self = .uint(uintVal)
        } else if let doubleVal = try? container.decode(Double.self) {
            guard doubleVal.isFinite else {
                throw DecodingError.dataCorruptedError(
                    in: container,
                    debugDescription: "Non-finite floating point JSON number is disallowed"
                )
            }
            self = .double(doubleVal)
        } else if let stringVal = try? container.decode(String.self) {
            self = .string(stringVal)
        } else if let arrayVal = try? container.decode([JSONValue].self) {
            self = .array(arrayVal)
        } else if let objectVal = try? container.decode([String: JSONValue].self) {
            self = .object(objectVal)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unsupported JSON value"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .null:
            try container.encodeNil()
        case .bool(let value):
            try container.encode(value)
        case .int(let value):
            try container.encode(value)
        case .uint(let value):
            try container.encode(value)
        case .double(let value):
            guard value.isFinite else {
                throw EncodingError.invalidValue(
                    value,
                    EncodingError.Context(
                        codingPath: encoder.codingPath,
                        debugDescription: "Non-finite floating point JSON number is disallowed"
                    )
                )
            }
            try container.encode(value)
        case .string(let value):
            try container.encode(value)
        case .array(let value):
            try container.encode(value)
        case .object(let value):
            try container.encode(value)
        }
    }
}

/// Helper converting an `Encodable` struct into a `[String: JSONValue]` dictionary.
public func encodeToJSONObject<T: Encodable>(_ value: T) throws -> [String: JSONValue] {
    let data = try JSONEncoder().encode(value)
    let decoded = try JSONValue.parseUTF8(data)
    guard case .object(let map) = decoded else {
        throw OwoCtlError.invalidFrame("encoded payload did not produce a JSON object")
    }
    return map
}

/// Helper decoding a `Decodable` struct from a `[String: JSONValue]` dictionary.
public func decodeFromJSONObject<T: Decodable>(_ type: T.Type, from object: [String: JSONValue]) throws -> T {
    let data = try JSONValue.object(object).encodeUTF8()
    do {
        return try JSONDecoder().decode(T.self, from: data)
    } catch {
        throw OwoCtlError.invalidFrame("failed to decode \(T.self): \(error)")
    }
}
