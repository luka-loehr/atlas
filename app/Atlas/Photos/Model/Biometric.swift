import LocalAuthentication

enum Biometric {
    /// Face ID / Touch ID (falls back to the device passcode). Returns true on
    /// success. Used to gate the Locked Folder.
    static func authenticate(reason: String) async -> Bool {
        let ctx = LAContext()
        return await withCheckedContinuation { cont in
            ctx.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, _ in
                cont.resume(returning: ok)
            }
        }
    }
}
