import Foundation
import Security
import CryptoKit

let compileServiceIdentifier = "in.openlatex.compile"
let compileRequestLimit = 2 * 1024 * 1024
let compileMetadataLimit = 8 * 1024 * 1024
let compileArtifactLimit = 32 * 1024 * 1024
let compileBookmarkLimit = 64 * 1024

func sha256Hex(_ data: Data) -> String {
    let digest = SHA256.hash(data: data)
    let digits: StaticString = "0123456789abcdef"
    return String(unsafeUninitializedCapacity: SHA256.byteCount * 2) { output in
        var index = 0
        for byte in digest {
            output[index] = digits.utf8Start[Int(byte >> 4)]
            output[index + 1] = digits.utf8Start[Int(byte & 15)]
            index += 2
        }
        return index
    }
}

@objc(OLCompileServiceProtocol)
protocol CompileServiceProtocol {
    func start(_ request: Data, bookmark: Data, withReply reply: @escaping (Data, Data) -> Void)
    func cancel(_ buildID: String, withReply reply: @escaping (Bool) -> Void)
}

struct CompileHeader: Decodable {
    let schemaVersion: UInt32
    let buildId: String
    let runtimeId: String
}

struct CompileArtifact: Codable {
    let path: String
    let mediaType: String
    let size: UInt64
    let sha256: String
}

struct CompileReply: Decodable {
    let schemaVersion: UInt32
    let buildId: String
    let state: String
    let error: CompileFailure?
    let artifacts: [CompileArtifact]
    let containmentQualified: Bool
}

struct CompileFailure: Codable, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

func failureReply(_ buildID: String, _ code: String, _ message: String) -> Data {
    let value: [String: Any] = [
        "schemaVersion": 1, "buildId": String(buildID.prefix(128)), "state": code == "cancelled" ? "cancelled" : "failed",
        "error": ["code": code, "message": String(message.prefix(2048))],
        "logs": "", "logsTruncated": false, "artifacts": [], "containmentQualified": false,
        "resourceConstraints": "Native containment and aggregate resource qualification remain release-blocking."
    ]
    return (try? JSONSerialization.data(withJSONObject: value)) ?? Data()
}

func configuredTeam(_ bundle: Bundle) throws -> String {
    guard let team = bundle.object(forInfoDictionaryKey: "OpenLaTeXTeamIdentifier") as? String,
          team.range(of: "^[A-Z0-9]{10}$", options: .regularExpression) != nil else {
        throw CompileFailure(code: "signingConfiguration", message: "An exact nonempty signing TeamID is required.")
    }
    return team
}

func signingRequirement(identifier: String, team: String) -> String {
    "anchor apple generic and identifier \"\(identifier)\" and certificate leaf[subject.OU] = \"\(team)\""
}

func authenticate(_ connection: NSXPCConnection, identifier: String, team: String) -> Bool {
    let text = signingRequirement(identifier: identifier, team: team)
    connection.setCodeSigningRequirement(text)
    var requirement: SecRequirement?
    guard SecRequirementCreateWithString(text as CFString, [], &requirement) == errSecSuccess,
          let requirement else { return false }
    var code: SecCode?
    let attributes = [kSecGuestAttributePid as String: NSNumber(value: connection.processIdentifier)] as CFDictionary
    guard SecCodeCopyGuestWithAttributes(nil, attributes, [], &code) == errSecSuccess, let code else { return false }
    return SecCodeCheckValidity(code, [], requirement) == errSecSuccess
}

func requireSandboxedService(team: String) throws {
    var dynamicCode: SecCode?
    var staticCode: SecStaticCode?
    var information: CFDictionary?
    var requirement: SecRequirement?
    let text = signingRequirement(identifier: compileServiceIdentifier, team: team)
    guard Bundle.main.bundleIdentifier == compileServiceIdentifier,
          SecCodeCopySelf([], &dynamicCode) == errSecSuccess, let dynamicCode,
          SecRequirementCreateWithString(text as CFString, [], &requirement) == errSecSuccess, let requirement,
          SecCodeCheckValidity(dynamicCode, [], requirement) == errSecSuccess,
          SecCodeCopyStaticCode(dynamicCode, [], &staticCode) == errSecSuccess, let staticCode,
          SecCodeCopySigningInformation(staticCode, SecCSFlags(rawValue: kSecCSSigningInformation), &information) == errSecSuccess,
          let values = information as? [String: Any],
          let entitlements = values[kSecCodeInfoEntitlementsDict as String] as? [String: Any],
          entitlements.count == 1, entitlements["com.apple.security.app-sandbox"] as? Bool == true else {
        throw CompileFailure(code: "serviceBoundary", message: "The compile service must have the exact Apple-signed identity and App Sandbox-only entitlement.")
    }
}
