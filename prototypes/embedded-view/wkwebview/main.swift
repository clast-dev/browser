// Throwaway prototype for #616: one WKWebView as a child view of a plain
// AppKit window that has its own native sidebar. Driven over stdin by
// ../measure.py; see ../README.md for the line protocol.
import AppKit
import WebKit

func say(_ line: String) {
    FileHandle.standardOutput.write((line + "\n").data(using: .utf8)!)
}

func epochMs() -> Double { Date().timeIntervalSince1970 * 1000 }

// Lets a click reach the page while the host window is not key; the
// measurement run never activates the app.
final class ClickThroughWebView: WKWebView {
    override func acceptsFirstMouse(for _: NSEvent?) -> Bool { true }
}

final class Host: NSObject, NSApplicationDelegate, WKNavigationDelegate, WKScriptMessageHandler {
    let pages: [String]
    var window: NSWindow!
    var web: WKWebView!
    var loadStart = 0.0
    var posted: [[String: Any]] = []
    var acks: [[String: Any]] = []

    init(pages: [String]) { self.pages = pages }

    func applicationDidFinishLaunching(_: Notification) {
        window = NSWindow(
            contentRect: NSRect(x: 60, y: 60, width: 1100, height: 720),
            styleMask: [.titled, .closable, .resizable, .miniaturizable],
            backing: .buffered, defer: false)
        window.title = "Host app - WKWebView child view"
        let content = NSView()
        window.contentView = content

        let sidebar = NSStackView()
        sidebar.orientation = .vertical
        sidebar.alignment = .leading
        sidebar.edgeInsets = NSEdgeInsets(top: 16, left: 12, bottom: 16, right: 12)
        sidebar.addArrangedSubview(NSTextField(labelWithString: "Native sidebar (AppKit)"))
        for page in pages {
            let button = NSButton(title: title(page), target: self, action: #selector(pick(_:)))
            button.identifier = NSUserInterfaceItemIdentifier(page)
            sidebar.addArrangedSubview(button)
        }

        let config = WKWebViewConfiguration()
        config.userContentController.add(self, name: "lat")
        web = ClickThroughWebView(frame: .zero, configuration: config)
        web.navigationDelegate = self
        for view in [sidebar, web!] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }
        NSLayoutConstraint.activate([
            sidebar.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            sidebar.topAnchor.constraint(equalTo: content.topAnchor),
            sidebar.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            sidebar.widthAnchor.constraint(equalToConstant: 200),
            web.leadingAnchor.constraint(equalTo: sidebar.trailingAnchor),
            web.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            web.topAnchor.constraint(equalTo: content.topAnchor),
            web.bottomAnchor.constraint(equalTo: content.bottomAnchor),
        ])
        // Show without activating, so the measurement run does not take focus.
        window.orderFrontRegardless()
        readCommands()
        say("READY pid=\(getpid()) window=\(window.windowNumber)")
    }

    // A short button title: the last path segment, else the host.
    func title(_ page: String) -> String {
        let url = URL(string: page)
        let last = url?.lastPathComponent ?? ""
        return last.count > 1 ? last : (url?.host ?? page)
    }

    @objc func pick(_ sender: NSButton) { load(sender.identifier!.rawValue) }

    func load(_ url: String) {
        loadStart = epochMs()
        web.load(URLRequest(url: URL(string: url)!))
    }

    func webView(_: WKWebView, didFinish _: WKNavigation!) {
        say(String(format: "LOADED %.0f %@", epochMs() - loadStart, web.url?.absoluteString ?? ""))
    }

    func webView(_: WKWebView, didFail _: WKNavigation!, withError error: Error) {
        say("FAILED \(error.localizedDescription)")
    }

    func webView(_: WKWebView, didFailProvisionalNavigation _: WKNavigation!, withError error: Error) {
        say("FAILED \(error.localizedDescription)")
    }

    func userContentController(_: WKUserContentController, didReceive message: WKScriptMessage) {
        acks.append(["message": message.body as? String ?? "", "t": epochMs()])
    }

    // Posts n key presses, then n clicks, through NSApp's event queue (the same
    // path real input takes after the window server) and records when each
    // was posted.
    func latency(_ n: Int) {
        posted = []
        acks = []
        window.makeFirstResponder(web)
        web.evaluateJavaScript("document.getElementById('field').focus()")
        var i = 0
        func step() {
            if i == 2 * n {
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { self.collect() }
                return
            }
            let isKey = i < n
            posted.append(["kind": isKey ? "key" : "click", "t0": epochMs()])
            if isKey { postKey() } else { postClick() }
            i += 1
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.15, execute: step)
        }
        step()
    }

    func postKey() {
        for type in [NSEvent.EventType.keyDown, .keyUp] {
            let event = NSEvent.keyEvent(
                with: type, location: .zero, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil,
                characters: "a", charactersIgnoringModifiers: "a",
                isARepeat: false, keyCode: 0)!
            NSApp.postEvent(event, atStart: false)
        }
    }

    func postClick() {
        let point = web.convert(NSPoint(x: web.bounds.midX, y: web.bounds.midY), to: nil)
        for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
            let event = NSEvent.mouseEvent(
                with: type, location: point, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil,
                eventNumber: 0, clickCount: 1, pressure: 1)!
            NSApp.postEvent(event, atStart: false)
        }
    }

    func collect() {
        web.evaluateJavaScript("__latencyResults()") { result, error in
            guard let page = result as? String else {
                say("FAILED latency: \(error?.localizedDescription ?? "no results")")
                return
            }
            let json = { (value: Any) in
                String(data: try! JSONSerialization.data(withJSONObject: value), encoding: .utf8)!
            }
            say("LATENCY {\"posted\":\(json(self.posted)),\"acks\":\(json(self.acks)),\"page\":\(page)}")
        }
    }

    func handle(_ line: String) {
        let parts = line.split(separator: " ", maxSplits: 1).map(String.init)
        let arg = parts.count > 1 ? parts[1] : ""
        let size = arg.split(separator: " ").compactMap { Double($0) }
        switch parts.first {
        case "load" where URL(string: arg)?.scheme != nil: load(arg)
        case "latency" where (1 ... 1000).contains(Int(arg) ?? 0): latency(Int(arg)!)
        case "resize" where size.count == 2:
            window.setContentSize(NSSize(width: size[0], height: size[1]))
            say("RESIZED")
        case "quit": NSApp.terminate(nil)
        default: say("UNKNOWN \(line)")
        }
    }

    func readCommands() {
        Thread {
            while let line = readLine() {
                DispatchQueue.main.async { self.handle(line) }
            }
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }.start()
    }
}

let pages = CommandLine.arguments.dropFirst().first?.split(separator: ",").map(String.init) ?? []
let app = NSApplication.shared
let host = Host(pages: pages)
app.delegate = host
app.setActivationPolicy(.regular)
app.run()
