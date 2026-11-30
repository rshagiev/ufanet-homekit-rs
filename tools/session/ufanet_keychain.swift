import Foundation
import Security

let arguments = Array(CommandLine.arguments.dropFirst())
let testItem = arguments.dropFirst().elementsEqual(["--self-test"])
#if UFANET_PUSH_STATE
let account = "push-state"
#else
let account = "session"
#endif
let item: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: "ufanet-smart-home",
    kSecAttrAccount as String: testItem ? "self-test-\(account)" : account,
]

func checked(_ status: OSStatus) {
    if status == errSecSuccess { return }
    FileHandle.standardError.write(Data("Keychain OSStatus \(status)\n".utf8))
    exit(status == errSecItemNotFound ? 3 : 1)
}

switch arguments.first {
case "read":
    guard isatty(STDOUT_FILENO) == 0 else { exit(2) }
    var query = item
    query[kSecReturnData as String] = true
    query[kSecMatchLimit as String] = kSecMatchLimitOne
    var result: CFTypeRef?
    checked(SecItemCopyMatching(query as CFDictionary, &result))
    guard let data = result as? Data else { exit(2) }
    FileHandle.standardOutput.write(data)
case "write":
    let data = FileHandle.standardInput.readDataToEndOfFile()
    guard !data.isEmpty, data.count <= 65536 else { exit(2) }
    let update = [kSecValueData as String: data]
    let status = SecItemUpdate(item as CFDictionary, update as CFDictionary)
    if status == errSecItemNotFound {
        let attributes = item.merging(update) { _, value in value }
        checked(SecItemAdd(attributes as CFDictionary, nil))
    } else {
        checked(status)
    }
case "delete" where testItem:
    checked(SecItemDelete(item as CFDictionary))
default:
    exit(2)
}
