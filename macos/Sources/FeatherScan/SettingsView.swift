import AppKit
import SwiftUI

struct SettingsView: View {
    @ObservedObject var model: AppModel

    var body: some View {
        TabView {
            GeneralSettings(model: model)
                .tabItem { Label("General", systemImage: "gearshape") }
            TitleSettings(model: model)
                .tabItem { Label("Smart Titles", systemImage: "sparkles") }
            ScannerSettings(model: model)
                .tabItem { Label("Scanner", systemImage: "scanner") }
        }
        .frame(width: 500)
    }
}

private struct GeneralSettings: View {
    @ObservedObject var model: AppModel
    @ObservedObject var updater = Updater.shared
    @State private var launchAtLogin = false

    var body: some View {
        Form {
            LabeledContent("Save scans to") {
                HStack {
                    Text(abbreviate(model.config.outputDir))
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .foregroundStyle(.secondary)
                    Button("Choose…", action: chooseFolder)
                }
            }
            Toggle("Remove blank back sides", isOn: binding(\.removeBlankPages))
            Toggle("Clean up page images", isOn: cleanBinding)
                .help("Straighten, crop and whiten pages for crisper text. Off keeps the scanner's original images.")
            Toggle("Open at login", isOn: $launchAtLogin)
                .onChange(of: launchAtLogin) { _, v in model.launchAtLogin = v }
            Section("Updates") {
                LabeledContent("Version") {
                    Text(updater.currentVersion).textSelection(.enabled)
                }
                Toggle("Check for updates automatically", isOn: $updater.checkAutomatically)
                    .help("Looks for a new version on GitHub about once a day.")
                Toggle("Install updates automatically", isOn: $updater.installAutomatically)
                    .disabled(!updater.checkAutomatically || !updater.canInstall)
                    .help(updater.canInstall
                          ? "Installs a new version once the scanner has been idle for a few minutes. Otherwise it waits in the menu."
                          : "This copy isn't signed with a Developer ID, so updates are downloaded from GitHub instead.")
            }
        }
        .formStyle(.grouped)
        .onAppear { launchAtLogin = model.launchAtLogin }
    }

    private func chooseFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.directoryURL = URL(fileURLWithPath: model.config.outputDir)
        if panel.runModal() == .OK, let url = panel.url {
            var c = model.config
            c.outputDir = url.path
            model.apply(c, apiKey: Keychain.apiKey())
        }
    }

    private var cleanBinding: Binding<Bool> {
        Binding(get: { model.config.cleanPages ?? true }, set: { v in
            var c = model.config
            c.cleanPages = v
            model.apply(c, apiKey: Keychain.apiKey())
        })
    }

    private func binding(_ path: WritableKeyPath<CoreConfig, Bool>) -> Binding<Bool> {
        Binding(get: { model.config[keyPath: path] }, set: { v in
            var c = model.config
            c[keyPath: path] = v
            model.apply(c, apiKey: Keychain.apiKey())
        })
    }
}

private struct TitleSettings: View {
    @ObservedObject var model: AppModel
    @State private var enabled = true
    @State private var baseURL = ""
    @State private var model_ = ""
    @State private var apiKey = ""

    /// Which service the list of models comes from.
    private struct Source: Equatable {
        var baseURL: String
        var apiKey: String
        var attempt = 0
    }

    @State private var source: Source?
    @State private var models: [String] = []
    @State private var loading = false
    @State private var loadError: String?
    @State private var custom = false
    @FocusState private var editingURL: Bool

    private static let openAI = "https://api.openai.com/v1"
    private static let defaultModel = CoreBridge.defaultConfig().llm.model
    private static let customTag = "custom model"

    var body: some View {
        Form {
            Toggle("Name scans with an LLM", isOn: $enabled)
            TextField("API base URL", text: $baseURL, prompt: Text(Self.openAI))
                .focused($editingURL)
            SecureField("API key", text: $apiKey, prompt: Text("sk-…"))
            Picker("Model", selection: modelBinding) {
                ForEach(choices, id: \.self) { id in
                    Text(label(id)).tag(id)
                }
                Divider()
                Text("Custom…").tag(Self.customTag)
            }
            if custom {
                TextField("Custom model", text: $model_, prompt: Text(Self.defaultModel))
            }
            if loading || loadError != nil {
                HStack {
                    Text(loadError.map { "Couldn't list models: \($0)" } ?? "Loading models…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    Spacer()
                    if !loading {
                        Button("Try Again") { loadModels(again: true) }.controlSize(.small)
                    }
                }
            }
            Text("Any OpenAI-compatible endpoint works. Recognized text from each scan is sent to it. The key is stored in your Keychain.")
                .font(.caption)
                .foregroundStyle(.secondary)
            HStack {
                Spacer()
                Button("Save", action: save).keyboardShortcut(.defaultAction)
            }
        }
        .formStyle(.grouped)
        .onAppear {
            enabled = model.config.llm.enabled
            baseURL = model.config.llm.baseUrl
            model_ = model.config.llm.model
            apiKey = Keychain.apiKey() ?? ""
            custom = false
        }
        // Once the key has been pasted or typed. The address waits until its field
        // is left, so the key never goes to a half-typed one.
        .task(id: apiKey) {
            try? await Task.sleep(for: .milliseconds(700))
            if !Task.isCancelled { loadModels() }
        }
        .onChange(of: editingURL) { _, editing in if !editing { loadModels() } }
        .onChange(of: enabled) { loadModels() }
        .task(id: source) { await fetchModels() }
    }

    /// The service's models, with the default first and the current one always there.
    private var choices: [String] {
        var ids = models
        if let i = ids.firstIndex(of: Self.defaultModel) {
            ids.insert(ids.remove(at: i), at: 0)
        }
        if !custom, !model_.isEmpty, !ids.contains(model_) { ids.insert(model_, at: 0) }
        return ids
    }

    private func label(_ id: String) -> String {
        if !models.isEmpty, !models.contains(id) { return "\(id) (not listed by this service)" }
        return id == Self.defaultModel ? "\(id) (recommended)" : id
    }

    private var modelBinding: Binding<String> {
        Binding(get: { custom ? Self.customTag : model_ }, set: { v in
            custom = v == Self.customTag
            if !custom { model_ = v }
        })
    }

    private var trimmedURL: String {
        let url = baseURL.trimmingCharacters(in: .whitespaces)
        return url.isEmpty ? Self.openAI : url
    }

    private var trimmedKey: String { apiKey.trimmingCharacters(in: .whitespacesAndNewlines) }

    private func loadModels(again: Bool = false) {
        guard !editingURL else { return }
        // OpenAI needs a key; a local server may not.
        guard enabled, !trimmedKey.isEmpty || !trimmedURL.contains("api.openai.com") else {
            source = nil
            return
        }
        source = Source(baseURL: trimmedURL, apiKey: trimmedKey, attempt: (source?.attempt ?? 0) + (again ? 1 : 0))
    }

    private func fetchModels() async {
        models = []
        loadError = nil
        loading = source != nil
        guard let source else { return }
        let llm = CoreConfig.LLM(enabled: true, baseUrl: source.baseURL, apiKey: source.apiKey, model: "")
        let list = await Task.detached { CoreBridge.models(llm) }.value
        // The key or address changed meanwhile; another request is on its way.
        guard !Task.isCancelled else { return }
        loading = false
        models = list.models ?? []
        loadError = list.error
    }

    private func save() {
        editingURL = false
        var c = model.config
        c.llm.enabled = enabled
        c.llm.baseUrl = trimmedURL
        let name = model_.trimmingCharacters(in: .whitespaces)
        c.llm.model = name.isEmpty ? Self.defaultModel : name
        model_ = c.llm.model
        custom = false
        model.apply(c, apiKey: trimmedKey)
    }
}

private struct ScannerSettings: View {
    @ObservedObject var model: AppModel
    @State private var ip = ""
    @State private var found: [CoreBridge.Found] = []
    @State private var searching = false
    @State private var confirmPair = false

    var body: some View {
        Form {
            LabeledContent("Status", value: model.message)
            HStack {
                TextField("Scanner IP", text: $ip, prompt: Text("Automatic"))
                Button(searching ? "Searching…" : "Find") { find() }.disabled(searching)
                Button("Use") { saveIP() }
            }
            ForEach(found) { s in
                Button("\(s.name) — \(s.ip)") { ip = s.ip; saveIP() }
                    .buttonStyle(.link)
            }
            Picker("Resolution", selection: dpiBinding) {
                Text("150 dpi").tag(150)
                Text("200 dpi").tag(200)
                Text("300 dpi").tag(300)
                Text("600 dpi").tag(600)
            }
            Toggle("Scan both sides", isOn: duplexBinding)
            Toggle("Use the settings of the profile tapped on the scanner", isOn: panelBinding)
            if let id = model.config.identity {
                LabeledContent("Paired as", value: id.userName)
            }
            HStack {
                Button(model.isPairing ? "Pairing…" : "Pair with Scanner") { confirmPair = true }
                    .disabled(model.isPairing)
                Spacer()
            }
            Text("Quit ScanSnap Home while using Feather Scan: only one app can hold the scanner. Feather Scan uses this computer's existing ScanSnap pairing if there is one; otherwise pair here, then pick this computer on the scanner's screen.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .formStyle(.grouped)
        .onAppear { ip = model.config.scannerIp ?? "" }
        .confirmationDialog("Pair with the scanner?", isPresented: $confirmPair) {
            Button("Pair") { model.pair() }
        } message: {
            Text("Adds this Mac as a computer on the scanner, keeping every computer and profile already there. Afterwards, tap the person icon on the scanner's screen and pick this Mac. A copy of the scanner's list is saved in ~/Library/Application Support/Feather Scan/backups.")
        }
    }

    private var dpiBinding: Binding<Int> {
        Binding(get: { model.config.scan.dpi }, set: { v in update { $0.scan.dpi = v } })
    }

    private var duplexBinding: Binding<Bool> {
        Binding(get: { model.config.scan.duplex }, set: { v in update { $0.scan.duplex = v } })
    }

    private var panelBinding: Binding<Bool> {
        Binding(get: { model.config.usePanelSettings }, set: { v in update { $0.usePanelSettings = v } })
    }

    private func update(_ f: (inout CoreConfig) -> Void) {
        var c = model.config
        f(&c)
        model.apply(c, apiKey: Keychain.apiKey())
    }

    private func saveIP() {
        let v = ip.trimmingCharacters(in: .whitespaces)
        update { $0.scannerIp = v.isEmpty ? nil : v }
    }

    private func find() {
        searching = true
        let target = ip
        Task.detached {
            let r = CoreBridge.discover(ip: target.isEmpty ? nil : target)
            await MainActor.run {
                found = r
                searching = false
            }
        }
    }
}

private func abbreviate(_ path: String) -> String {
    let home = NSHomeDirectory()
    return path.hasPrefix(home) ? "~" + path.dropFirst(home.count) : path
}
