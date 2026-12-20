import Darwin
import Foundation
import Security

// Compare the actual code requirements, including the signer. A bundle ID
// alone matches both an ad-hoc build and the local development certificate.
func identity(_ url: URL) -> (code: SecStaticCode, requirement: SecRequirement)? {
    var code: SecStaticCode?
    var requirement: SecRequirement?
    var info: CFDictionary?
    let flags = SecCSFlags(rawValue: kSecCSStrictValidate | kSecCSCheckNestedCode | kSecCSCheckAllArchitectures)
    guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
          SecStaticCodeCheckValidity(code, flags, nil) == errSecSuccess,
          SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
          let signing = info as? [String: Any],
          signing[kSecCodeInfoIdentifier as String] as? String == "com.macrdp.app",
          signing[kSecCodeInfoCertificates as String] != nil,
          SecCodeCopyDesignatedRequirement(code, [], &requirement) == errSecSuccess, let requirement else {
        fputs("无法确认 \(url.path) 的稳定签名。请检查证书和应用完整性。\n", stderr)
        return nil
    }
    return (code, requirement)
}

guard CommandLine.arguments.count == 3 else {
    fputs("Usage: swift install.swift <built.app> <destination.app>\n", stderr)
    exit(2)
}
let source = URL(fileURLWithPath: CommandLine.arguments[1])
let destination = URL(fileURLWithPath: CommandLine.arguments[2])
func install() throws -> Bool {
    let files = FileManager.default
    let directory = try files.url(for: .itemReplacementDirectory, in: .userDomainMask,
                                  appropriateFor: destination, create: true)
    defer { try? files.removeItem(at: directory) }
    let staged = directory.appendingPathComponent("macrdp.app")
    try files.copyItem(at: source, to: staged)
    guard let candidate = identity(staged) else { return false }
    if !files.fileExists(atPath: destination.path) {
        try files.moveItem(at: staged, to: destination)
        return true
    }
    guard let current = identity(destination) else { return false }
    guard SecStaticCodeCheckValidity(candidate.code, [], current.requirement) == errSecSuccess,
          SecStaticCodeCheckValidity(current.code, [], candidate.requirement) == errSecSuccess else {
        fputs("新旧 macrdp 签名身份不兼容，已保留原版。请用原签名证书重新构建。\n", stderr)
        return false
    }
    guard renamex_np(staged.path, destination.path, UInt32(RENAME_SWAP)) == 0 else {
        perror("macrdp")
        return false
    }
    return true
}

do {
    exit(try install() ? 0 : 1)
} catch {
    fputs("macrdp 安装失败，\(error.localizedDescription)\n", stderr)
    exit(1)
}
