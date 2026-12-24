import AppKit
import Foundation
import ServiceManagement
import UniformTypeIdentifiers
import UserNotifications

struct SavedScan: Identifiable, Codable, Equatable {
    var id = UUID()
    var path: String
    var title: String
    var pages: Int
    var date = Date()
}

/// A document with a problem, from the core's `attention` event.
struct ProblemScan: Identifiable, Equatable {
    var id: String
    var title: String
    /// The PDF, if one was saved.
    var path: String?
    /// Folder with the original page images.
    var originals: String
    var issues: [String]
    /// Pages may be missing because the scan itself stopped early.
    var incomplete: Bool
    /// Every problem is about missing pages, which processing again can't bring back.
    private var onlyIncomplete: Bool

    /// Whether processing the stored pages again could help.
    var canReprocess: Bool {
        guard onlyIncomplete, let path else { return true }
        return !FileManager.default.fileExists(atPath: path)
    }

    init?(_ e: [String: Any]) {
        guard let id = e["id"] as? String, let originals = e["originals"] as? String else { return nil }
        self.id = id
        self.originals = originals
        title = e["title"] as? String ?? id
        path = e["path"] as? String
        issues = issueMessages(e["issues"])
        incomplete = issueKinds(e["issues"]).contains("scan")
        onlyIncomplete = isOnlyIncomplete(e["issues"])
    }
}

private func issueKinds(_ v: Any?) -> [String] {
    (v as? [[String: Any]] ?? []).compactMap { $0["kind"] as? String }
}

private func isOnlyIncomplete(_ v: Any?) -> Bool {
    let kinds = issueKinds(v)
    return !kinds.isEmpty && kinds.allSatisfy { $0 == "scan" }
}

private func issueMessages(_ v: Any?) -> [String] {
    (v as? [[String: Any]] ?? []).compactMap { $0["message"] as? String }
}

@MainActor
final class AppModel: ObservableObject {
    enum State: String {
        case searching, connecting, ready, scanning, notPaired = "not_paired", offline, stopped
    }

    @Published private(set) var state: State = .searching
    @Published private(set) var message = "Starting…"
    @Published private(set) var scannerName: String?
    @Published private(set) var activity: String?
    @Published private(set) var recent: [SavedScan] = []
    @Published private(set) var problems: [ProblemScan] = []
    @Published var config: CoreConfig

    private var core: CoreBridge!
    private let notifier = Notifier()

    init() {
        config = CoreConfig.load()
        if let data = UserDefaults.standard.data(forKey: "recent"),
           let r = try? JSONDecoder().decode([SavedScan].self, from: data) {
            recent = r
        }
        core = CoreBridge { [weak self] event in self?.handle(event) }
        notifier.setUp()
        Updater.shared.isBusy = { [weak self] in self?.isWorking ?? false }
        Updater.shared.start()
        if !core.start(configJSON: config.json(apiKey: Keychain.apiKey())) {
            state = .offline
            message = "Settings are invalid; open Settings to fix them."
        }
    }

    @Published private(set) var menuBarIcon = FeatherIcon.still(dimmed: true)
    /// Held while a scan runs, so macOS doesn't nap or sleep the app mid-job.
    private var workToken: NSObjectProtocol?

    /// A scan is feeding paper or its PDF is being made.
    private var isWorking: Bool { state == .scanning || activity != nil }

    /// Animates the feather while a scan runs; dims it while the scanner is unreachable.
    private func updateIcon() {
        if isWorking { Updater.shared.lastBusy = Date() }
        if isWorking, workToken == nil {
            workToken = ProcessInfo.processInfo.beginActivity(
                options: [.userInitiated, .idleSystemSleepDisabled], reason: "Scanning and saving a document")
        } else if !isWorking, let token = workToken {
            ProcessInfo.processInfo.endActivity(token)
            workToken = nil
        }
        // The label stays a static image; the shimmer is a Core Animation effect on
        // the status item's button, so it costs almost nothing while it runs.
        let still = FeatherIcon.still(dimmed: state != .ready && !isWorking, warning: !problems.isEmpty)
        if still !== menuBarIcon { menuBarIcon = still }
        if isWorking { MenuBarShimmer.start() } else { MenuBarShimmer.stop() }
    }

    var isReady: Bool { state == .ready }

    /// Paper is feeding or a PDF is being made; updates wait for this to finish.
    var isBusy: Bool { isWorking }

    func scanNow() { core.scanNow() }

    /// Pairs this computer with the scanner without ScanSnap Home.
    func pair() {
        isPairing = true
        core.pair()
    }

    @Published private(set) var isPairing = false

    /// Saves settings and hands them to the running core.
    func apply(_ newConfig: CoreConfig, apiKey: String?) {
        config = newConfig
        config.save()
        Keychain.setAPIKey(apiKey)
        core.setConfig(config.json(apiKey: apiKey))
    }

    func openOutputFolder() {
        let url = URL(fileURLWithPath: config.outputDir)
        try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        NSWorkspace.shared.open(url)
    }

    func reprocess(_ problem: ProblemScan) { core.reprocess(problem.id) }

    func dismiss(_ problem: ProblemScan) { core.dismiss(problem.id) }

    /// Asks for saved PDFs and runs text recognition and naming on them again.
    func chooseAndReprocess() {
        let panel = NSOpenPanel()
        panel.message = "Choose scans to redo text recognition and smart titles for."
        panel.prompt = "Reprocess"
        panel.allowedContentTypes = [.pdf]
        panel.allowsMultipleSelection = true
        panel.directoryURL = URL(fileURLWithPath: config.outputDir)
        NSApp.activate()
        guard panel.runModal() == .OK else { return }
        for url in panel.urls { core.reprocess(url.path) }
    }

    func showOriginals(_ problem: ProblemScan) {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: problem.originals)])
    }

    func open(path: String) {
        NSWorkspace.shared.open(URL(fileURLWithPath: path))
    }

    func open(_ scan: SavedScan) {
        NSWorkspace.shared.open(URL(fileURLWithPath: scan.path))
    }

    func reveal(_ scan: SavedScan) {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: scan.path)])
    }

    var launchAtLogin: Bool {
        get { SMAppService.mainApp.status == .enabled }
        set {
            do {
                if newValue { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            } catch {
                NSLog("Feather Scan: launch at login: \(error)")
            }
            objectWillChange.send()
        }
    }

    private func handle(_ e: [String: Any]) {
        defer { updateIcon() }
        switch e["type"] as? String {
        case "status":
            state = State(rawValue: e["state"] as? String ?? "") ?? state
            message = e["message"] as? String ?? ""
            if let s = e["scanner"] as? [String: Any], let name = s["name"] as? String { scannerName = name }
            if state == .ready || state == .offline { activity = activity?.hasPrefix("Saving") == true ? activity : nil }
        case "scan_started":
            activity = "Scanning…"
        case "page":
            let n = e["sheets"] as? Int ?? 0
            activity = "Scanning… \(n) sheet\(n == 1 ? "" : "s")"
        case "processing":
            activity = "Saving PDF…"
        case "saved":
            activity = nil
            let scan = SavedScan(path: e["path"] as? String ?? "", title: e["title"] as? String ?? "Scan",
                                 pages: e["pages"] as? Int ?? 0)
            if let old = e["replaced"] as? String { recent.removeAll { $0.path == old } }
            recent.insert(scan, at: 0)
            recent = Array(recent.prefix(8))
            if let data = try? JSONEncoder().encode(recent) { UserDefaults.standard.set(data, forKey: "recent") }
            if let t = e["timings"] as? [String: Any] {
                NSLog("Feather Scan: saved \(scan.pages) pages; scan \(e["scan_ms"] ?? "?") ms, timings \(t)")
            }
            var body = "\(scan.pages) page\(scan.pages == 1 ? "" : "s")"
            let issues = issueMessages(e["issues"])
            if !issues.isEmpty {
                // Reprocessing an incomplete scan can't add its missing pages; the
                // user was told when it was first saved, and the menu still lists it.
                if e["replaced"] is String, isOnlyIncomplete(e["issues"]) {
                    body = "Reprocessed \(body)"
                } else {
                    body = "Needs attention: " + issues.joined(separator: " · ")
                }
                appLog("saved with problems: \(scan.path): \(issues.joined(separator: " · "))")
            }
            notifier.post(title: scan.title, body: body, path: scan.path)
        case "attention":
            problems = (e["items"] as? [[String: Any]] ?? []).compactMap(ProblemScan.init)
        case "save_failed":
            activity = nil
            let message = e["message"] as? String ?? "A document couldn't be saved"
            appLog("save failed: \(message)")
            notifier.post(title: "Scan needs attention", body: message, path: nil)
        case "paired":
            isPairing = false
            notifier.post(title: "Paired with the scanner", body: e["message"] as? String ?? "", path: nil)
        case "error":
            activity = nil
            isPairing = false
            notifier.post(title: "Feather Scan", body: e["message"] as? String ?? "Something went wrong", path: nil)
        case "identity":
            if let raw = e["identity"],
               let data = try? JSONSerialization.data(withJSONObject: raw),
               let id = try? CoreConfig.decoder.decode(CoreConfig.Identity.self, from: data) {
                config.identity = id
                config.save()
            }
        default:
            break
        }
    }
}

/// Appends a line to ~/Library/Logs/Feather Scan/app.log (next to the core's events.log).
func appLog(_ message: String) {
    let dir = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/Feather Scan")
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let url = dir.appendingPathComponent("app.log")
    let line = "\(ISO8601DateFormatter().string(from: Date())) \(message)\n"
    if let h = try? FileHandle(forWritingTo: url) {
        h.seekToEndOfFile()
        h.write(Data(line.utf8))
        try? h.close()
    } else {
        try? Data(line.utf8).write(to: url)
    }
}

/// Posts "scan saved" notifications; clicking one opens the PDF.
final class Notifier: NSObject, UNUserNotificationCenterDelegate {
    func setUp() {
        let c = UNUserNotificationCenter.current()
        c.delegate = self
        c.requestAuthorization(options: [.alert, .sound]) { granted, error in
            appLog("notifications: granted=\(granted) error=\(String(describing: error))")
        }
    }

    func post(title: String, body: String, path: String?) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        if let path { content.userInfo = ["path": path] }
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)) { error in
            if let error { appLog("notification failed: \(error)") }
        }
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler done: @escaping () -> Void) {
        if let path = response.notification.request.content.userInfo["path"] as? String {
            NSWorkspace.shared.open(URL(fileURLWithPath: path))
        }
        done()
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                withCompletionHandler done: @escaping (UNNotificationPresentationOptions) -> Void) {
        done([.banner, .sound])
    }
}
