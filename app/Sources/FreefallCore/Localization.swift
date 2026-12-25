import Foundation

/// The interface text for `key` in the user's language: Simplified Chinese
/// when the app bundle has a `zh-Hans.lproj` localization and the Mac is set
/// to it, English otherwise (the key itself).
///
/// With arguments, `key` is a format string (`%@` for text, `%lld` for
/// whole numbers, `%%` for a literal percent sign). SwiftUI views whose text
/// is a plain literal (`Text("Continue")`, `Button("Skip")`) are localized
/// by SwiftUI from the same `Localizable.strings`; this function is for
/// strings built in code, passed as variables, or shown by AppKit.
public func L(_ key: String, _ args: CVarArg...) -> String {
    let format = NSLocalizedString(key, comment: "")
    guard !args.isEmpty else { return format }
    return String(format: format, arguments: args)
}
