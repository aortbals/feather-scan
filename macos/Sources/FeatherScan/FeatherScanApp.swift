import CFeather
import SwiftUI

@main
enum Main {
    static func main() {
        // The core starts copies of this executable for text recognition; those exit here.
        feather_init()
        FeatherScanApp.main()
    }
}

struct FeatherScanApp: App {
    @StateObject private var model = AppModel()

    var body: some Scene {
        MenuBarExtra {
            MenuContent(model: model)
        } label: {
            Image(nsImage: model.menuBarIcon)
        }
        .menuBarExtraStyle(.menu)

        Settings {
            SettingsView(model: model)
        }
    }
}

struct MenuContent: View {
    @ObservedObject var model: AppModel
    @ObservedObject var updater = Updater.shared
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        Text(model.activity ?? model.message)
        if let name = model.scannerName, model.isReady {
            Text(name).font(.caption)
        }
        if !model.problems.isEmpty {
            Divider()
            Menu("⚠︎ Needs Attention (\(model.problems.count))") {
                ForEach(model.problems) { p in
                    Menu(p.title) {
                        ForEach(Array(p.issues.enumerated()), id: \.offset) { _, issue in
                            Text(issue)
                        }
                        if p.incomplete {
                            Text("Scan any missing pages again, then mark this as reviewed")
                        }
                        Divider()
                        if p.canReprocess {
                            Button("Reprocess") { model.reprocess(p) }
                        }
                        if let path = p.path {
                            Button("Open PDF") { model.open(path: path) }
                        }
                        Button("Show Original Pages in Finder") { model.showOriginals(p) }
                        Divider()
                        Button("Mark as Reviewed") { model.dismiss(p) }
                    }
                }
            }
        }
        Divider()
        Button("Scan Now") { model.scanNow() }
            .keyboardShortcut("s")
            .disabled(!model.isReady)
        Button("Open Scans Folder") { model.openOutputFolder() }
            .keyboardShortcut("o")
        Button("Reprocess Scans…") {
            // Let the menu close before the panel runs.
            DispatchQueue.main.async { model.chooseAndReprocess() }
        }
        if !model.recent.isEmpty {
            Menu("Recent Scans") {
                ForEach(model.recent) { scan in
                    Button(scan.title) { model.open(scan) }
                }
                if let last = model.recent.first {
                    Divider()
                    Button("Show Latest in Finder") { model.reveal(last) }
                }
            }
        }
        Divider()
        if let update = updater.available {
            Button(updateTitle(update)) { updater.install() }
                .disabled(updater.phase != .idle || model.isBusy)
        } else {
            Button(updater.phase == .checking ? "Checking for Updates…" : updater.note ?? "Check for Updates…") {
                Task { await updater.check(manual: true) }
            }
            .disabled(updater.phase != .idle)
        }
        Button("Settings…") { showSettings() }
            .keyboardShortcut(",")
        Button("Quit Feather Scan") { NSApplication.shared.terminate(nil) }
            .keyboardShortcut("q")
    }
}

extension MenuContent {
    func updateTitle(_ update: Updater.Release) -> String {
        switch updater.phase {
        case .downloading: "Downloading \(update.version)…"
        case .installing: "Installing \(update.version)…"
        default: updater.canInstall ? "Install Update \(update.version)" : "Download Update \(update.version)…"
        }
    }

    /// A menu bar app isn't active when its menu is used, so a newly opened (or
    /// already open) Settings window would sit behind other apps' windows.
    /// Open it, then bring the app and the window to the front once the menu has closed.
    func showSettings() {
        openSettings()
        DispatchQueue.main.async {
            NSApp.activate()
            let window = NSApp.windows.first { $0.identifier?.rawValue == "com_apple_SwiftUI_Settings_window" }
            window?.makeKeyAndOrderFront(nil)
            window?.orderFrontRegardless()
        }
    }
}
