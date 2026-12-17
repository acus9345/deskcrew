// Throwaway native AppKit window for tests/macos_desktop.rs.
// Records every control action, menu command, dialog event, key, and canvas stroke to a log file.
// Compiled once per test run via: swiftc -framework AppKit tests/mac_form.swift -o <tmp>/mac_form

import AppKit
import Foundation

final class EventLog {
    private let url: URL
    private let lock = NSLock()

    init(path: String) {
        self.url = URL(fileURLWithPath: path)
        FileManager.default.createFile(atPath: path, contents: nil, attributes: nil)
    }

    func note(_ line: String) {
        lock.lock()
        defer { lock.unlock() }
        guard let data = (line + "\n").data(using: .utf8) else { return }
        if let fh = try? FileHandle(forWritingTo: url) {
            fh.seekToEndOfFile()
            fh.write(data)
            try? fh.synchronize()
            try? fh.close()
        }
    }
}

final class FlippedView: NSView {
    override var isFlipped: Bool { true }
}

final class LoggingTextField: NSTextField {
    var onValueChange: ((String) -> Void)?
    var onKey: ((UInt16) -> Void)?

    override var stringValue: String {
        didSet { onValueChange?(stringValue) }
    }

    override func setAccessibilityValue(_ value: Any?) {
        if let s = value as? String {
            self.stringValue = s
        } else {
            super.setAccessibilityValue(value)
            onValueChange?(self.stringValue)
        }
    }

    override func keyDown(with event: NSEvent) {
        onKey?(event.keyCode)
        super.keyDown(with: event)
    }
}

final class PadView: NSView {
    private let log: EventLog
    private var strokes: [[NSPoint]] = []
    private var currentStroke: [NSPoint] = []
    private var leftMoves = 0
    private var rightMoves = 0
    private var otherMoves = 0
    private var pens: [Double] = []
    private var tablet = false

    init(frame: NSRect, log: EventLog) {
        self.log = log
        super.init(frame: frame)
        self.setAccessibilityElement(true)
        self.setAccessibilityRole(.image)
        self.setAccessibilityLabel("Pad")
        self.setAccessibilityIdentifier("Pad")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        NSColor(srgbRed: 250.0 / 255.0, green: 240.0 / 255.0, blue: 0.0, alpha: 1.0).setFill()
        bounds.fill()

        NSColor(srgbRed: 20.0 / 255.0, green: 20.0 / 255.0, blue: 20.0 / 255.0, alpha: 1.0).setStroke()
        for stroke in strokes where stroke.count >= 2 {
            let path = NSBezierPath()
            path.lineWidth = 3.0
            path.move(to: stroke[0])
            for pt in stroke.dropFirst() {
                path.line(to: pt)
            }
            path.stroke()
        }
    }

    private func local(_ event: NSEvent) -> (Int, Int, NSPoint) {
        let pt = convert(event.locationInWindow, from: nil)
        return (Int(pt.x.rounded()), Int(pt.y.rounded()), pt)
    }

    private func modsString(_ flags: NSEvent.ModifierFlags) -> String {
        var names: [String] = []
        if flags.contains(.shift) { names.append("Shift") }
        if flags.contains(.control) { names.append("Control") }
        if flags.contains(.option) { names.append("Option") }
        if flags.contains(.command) { names.append("Command") }
        return names.isEmpty ? "None" : names.joined(separator: ",")
    }

    override func mouseDown(with event: NSEvent) {
        let (x, y, pt) = local(event)
        leftMoves = 0
        currentStroke = [pt]
        pens = [Double(event.pressure)]
        tablet = event.subtype == .tabletPoint
        log.note("down Left \(x),\(y) mods=\(modsString(event.modifierFlags))")
        if event.clickCount == 2 {
            log.note("double \(x),\(y)")
        }
    }

    override func mouseDragged(with event: NSEvent) {
        let (_, _, pt) = local(event)
        leftMoves += 1
        currentStroke.append(pt)
        pens.append(Double(event.pressure))
        if event.subtype == .tabletPoint { tablet = true }
    }

    override func mouseUp(with event: NSEvent) {
        let (x, y, pt) = local(event)
        currentStroke.append(pt)
        if currentStroke.count >= 2 {
            strokes.append(currentStroke)
            needsDisplay = true
        }
        currentStroke = []
        log.note("up Left \(x),\(y) moves=\(leftMoves)")
        if let lo = pens.min(), let hi = pens.max() {
            log.note(String(format: "pressure min=%.2f max=%.2f tablet=%d", lo, hi, tablet ? 1 : 0))
        }
    }

    override func rightMouseDown(with event: NSEvent) {
        let (x, y, _) = local(event)
        rightMoves = 0
        log.note("down Right \(x),\(y) mods=\(modsString(event.modifierFlags))")
    }

    override func rightMouseDragged(with event: NSEvent) {
        rightMoves += 1
    }

    override func rightMouseUp(with event: NSEvent) {
        let (x, y, _) = local(event)
        log.note("up Right \(x),\(y) moves=\(rightMoves)")
    }

    override func otherMouseDown(with event: NSEvent) {
        let (x, y, _) = local(event)
        let name = event.buttonNumber == 2 ? "Middle" : "Other"
        otherMoves = 0
        log.note("down \(name) \(x),\(y) mods=\(modsString(event.modifierFlags))")
    }

    override func otherMouseDragged(with event: NSEvent) {
        otherMoves += 1
    }

    override func otherMouseUp(with event: NSEvent) {
        let (x, y, _) = local(event)
        let name = event.buttonNumber == 2 ? "Middle" : "Other"
        log.note("up \(name) \(x),\(y) moves=\(otherMoves)")
    }
}

/// Custom-drawn view with NO accessibility children or text: only Vision OCR can read its words.
final class OcrCanvasView: NSView {
    private let log: EventLog

    init(frame: NSRect, log: EventLog) {
        self.log = log
        super.init(frame: frame)
        self.setAccessibilityElement(false)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func isAccessibilityElement() -> Bool { false }
    override func accessibilityChildren() -> [Any]? { [] }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.white.setFill()
        bounds.fill()

        let attrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.boldSystemFont(ofSize: 28),
            .foregroundColor: NSColor.black,
        ]
        ("VISION OCR" as NSString).draw(at: NSPoint(x: 16, y: 40), withAttributes: attrs)
        ("TARGET 42" as NSString).draw(at: NSPoint(x: 16, y: 100), withAttributes: attrs)
        ("CANVAS 99" as NSString).draw(at: NSPoint(x: 16, y: 160), withAttributes: attrs)
    }

    override func mouseDown(with event: NSEvent) {
        let pt = convert(event.locationInWindow, from: nil)
        log.note("ocr_click \(Int(pt.x.rounded())),\(Int(pt.y.rounded()))")
    }
}

final class CoverView: NSView {
    override func draw(_ dirtyRect: NSRect) {
        NSColor(srgbRed: 20.0 / 255.0, green: 60.0 / 255.0, blue: 200.0 / 255.0, alpha: 1.0).setFill()
        bounds.fill()
    }
}

final class AppController: NSObject, NSApplicationDelegate, NSTextFieldDelegate, NSTableViewDataSource, NSTableViewDelegate {
    private let titleText: String
    private let log: EventLog
    private let posX: Int
    private let posY: Int
    private let coverMode: Bool
    private let noActivate: Bool

    private var window: NSWindow!
    private var rootView: FlippedView!
    private var statusLabel: NSTextField!
    private var betaButton: NSButton?
    private var wrapBox: NSButton!
    private var field: LoggingTextField!
    private var popup: NSPopUpButton!
    private var tableView: NSTableView!
    private var lastLoggedField = "start"

    private let rowData: [(String, String)] = (1...30).map { ("Row \($0)", "Info \($0)") }

    init(title: String, log: EventLog, x: Int, y: Int, coverMode: Bool, noActivate: Bool) {
        self.titleText = title
        self.log = log
        self.posX = x
        self.posY = y
        self.coverMode = coverMode
        self.noActivate = noActivate
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        buildMenuBar()
        buildWindow()
        if noActivate {
            window.orderFront(nil)
        } else {
            NSRunningApplication.current.activate(options: [.activateAllWindows, .activateIgnoringOtherApps])
            window.makeKeyAndOrderFront(nil)
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) { [weak self] in
            guard let self = self else { return }
            self.log.note("ready win=\(self.window.windowNumber) pid=\(ProcessInfo.processInfo.processIdentifier)")
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    private func buildMenuBar() {
        let mainMenu = NSMenu()

        // App menu (index 0, required by macOS).
        let appMenuItem = NSMenuItem()
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Quit", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appMenuItem.submenu = appMenu
        mainMenu.addItem(appMenuItem)

        // File menu with Save (Cmd+S).
        let fileMenuItem = NSMenuItem(title: "File", action: nil, keyEquivalent: "")
        let fileMenu = NSMenu(title: "File")
        fileMenu.autoenablesItems = false
        let saveItem = NSMenuItem(title: "Save", action: #selector(menuSave), keyEquivalent: "s")
        saveItem.target = self
        fileMenu.addItem(saveItem)
        fileMenuItem.submenu = fileMenu
        mainMenu.addItem(fileMenuItem)

        // Edit menu so standard Cmd+C/V/X/A and Edit -> Paste work via AXMenuBar.
        let editMenuItem = NSMenuItem(title: "Edit", action: nil, keyEquivalent: "")
        let editMenu = NSMenu(title: "Edit")
        editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        editMenuItem.submenu = editMenu
        mainMenu.addItem(editMenuItem)

        // Classic menu with enabled Pick and disabled Unavailable.
        let classicMenuItem = NSMenuItem(title: "Classic", action: nil, keyEquivalent: "")
        let classicMenu = NSMenu(title: "Classic")
        classicMenu.autoenablesItems = false
        let pickItem = NSMenuItem(title: "Pick", action: #selector(menuPick), keyEquivalent: "")
        pickItem.target = self
        classicMenu.addItem(pickItem)
        let unavailableItem = NSMenuItem(title: "Unavailable", action: nil, keyEquivalent: "")
        unavailableItem.isEnabled = false
        classicMenu.addItem(unavailableItem)
        classicMenuItem.submenu = classicMenu
        mainMenu.addItem(classicMenuItem)

        NSApp.mainMenu = mainMenu
    }

    private func buildWindow() {
        let winW: CGFloat = 680
        let winH: CGFloat = 460
        let screenH = NSScreen.screens.first?.frame.height ?? 900.0
        let appKitY = max(40.0, screenH - CGFloat(posY) - winH)
        let frame = NSRect(x: CGFloat(posX), y: appKitY, width: winW, height: winH)

        window = NSWindow(
            contentRect: frame,
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.title = titleText
        window.isReleasedWhenClosed = false

        if coverMode {
            window.contentView = CoverView(frame: NSRect(x: 0, y: 0, width: winW, height: winH))
            return
        }

        rootView = FlippedView(frame: NSRect(x: 0, y: 0, width: winW, height: winH))
        window.contentView = rootView

        statusLabel = NSTextField(labelWithString: "Ready")
        statusLabel.frame = NSRect(x: 12, y: 12, width: 320, height: 22)
        statusLabel.setAccessibilityIdentifier("Status")
        rootView.addSubview(statusLabel)

        let alpha = makeButton("Alpha", x: 12, action: #selector(clickAlpha))
        rootView.addSubview(alpha)

        let beta = makeButton("Beta", x: 102, action: #selector(clickBeta))
        betaButton = beta
        rootView.addSubview(beta)

        rootView.addSubview(makeButton("Dialog", x: 192, action: #selector(clickDialog)))
        rootView.addSubview(makeButton("Rebuild", x: 282, action: #selector(clickRebuild)))
        rootView.addSubview(makeButton("Vanish", x: 372, action: #selector(clickVanish)))

        wrapBox = NSButton(checkboxWithTitle: "Wrap", target: self, action: #selector(toggleWrap))
        wrapBox.frame = NSRect(x: 12, y: 78, width: 80, height: 24)
        wrapBox.setAccessibilityIdentifier("Wrap")
        rootView.addSubview(wrapBox)

        field = LoggingTextField(frame: NSRect(x: 98, y: 78, width: 170, height: 24))
        field.stringValue = "start"
        field.placeholderString = "Field"
        field.setAccessibilityIdentifier("Field")
        field.setAccessibilityLabel("Field")
        field.delegate = self
        field.onValueChange = { [weak self] val in self?.recordField(val) }
        field.onKey = { [weak self] code in self?.log.note("key \(code)") }
        rootView.addSubview(field)

        let secret = NSSecureTextField(frame: NSRect(x: 276, y: 78, width: 92, height: 24))
        secret.stringValue = "s3cr3t"
        secret.setAccessibilityIdentifier("Secret")
        secret.setAccessibilityLabel("Secret")
        rootView.addSubview(secret)

        popup = NSPopUpButton(frame: NSRect(x: 376, y: 76, width: 100, height: 28), pullsDown: false)
        popup.addItems(withTitles: ["Red", "Green", "Blue"])
        popup.selectItem(at: 0)
        popup.target = self
        popup.action = #selector(colourChanged)
        popup.setAccessibilityIdentifier("Colour")
        popup.setAccessibilityLabel("Colour")
        rootView.addSubview(popup)

        let scroll = NSScrollView(frame: NSRect(x: 486, y: 40, width: 182, height: 144))
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder

        tableView = NSTableView(frame: scroll.bounds)
        tableView.setAccessibilityIdentifier("Rows")
        tableView.setAccessibilityLabel("Rows")
        let itemCol = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("Item"))
        itemCol.title = "Item"
        itemCol.width = 80
        let noteCol = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("Note"))
        noteCol.title = "Note"
        noteCol.width = 80
        tableView.addTableColumn(itemCol)
        tableView.addTableColumn(noteCol)
        tableView.dataSource = self
        tableView.delegate = self
        tableView.rowHeight = 20
        scroll.documentView = tableView
        rootView.addSubview(scroll)

        // Place OcrCanvasView on the left (clear of NSTableView's off-screen row rects on the right)
        // so look::empty_area always detects it as an AX-invisible canvas.
        let ocr = OcrCanvasView(frame: NSRect(x: 12, y: 196, width: 300, height: 248), log: log)
        rootView.addSubview(ocr)

        let pad = PadView(frame: NSRect(x: 324, y: 196, width: 344, height: 248), log: log)
        rootView.addSubview(pad)
    }

    private func makeButton(_ title: String, x: CGFloat, action: Selector) -> NSButton {
        let b = NSButton(title: title, target: self, action: action)
        b.frame = NSRect(x: x, y: 40, width: 82, height: 28)
        b.bezelStyle = .rounded
        b.setAccessibilityIdentifier(title)
        return b
    }

    private func recordField(_ val: String) {
        if val != lastLoggedField {
            lastLoggedField = val
            log.note("field \(val)")
        }
    }

    func controlTextDidChange(_ obj: Notification) {
        if let tf = obj.object as? NSTextField, tf === field {
            recordField(tf.stringValue)
        }
    }

    @objc private func clickAlpha() {
        log.note("click Alpha")
        statusLabel.stringValue = "Pressed Alpha"
    }

    @objc private func clickBeta() {
        log.note("click Beta")
        statusLabel.stringValue = "Pressed Beta"
    }

    @objc private func clickDialog() {
        log.note("dialog open")
        let alert = NSAlert()
        alert.messageText = "Check"
        alert.informativeText = "Are you sure"
        alert.addButton(withTitle: "OK")
        alert.beginSheetModal(for: window) { [weak self] _ in
            self?.log.note("dialog closed")
        }
    }

    @objc private func clickRebuild() {
        betaButton?.removeFromSuperview()
        let rebuilt = makeButton("Beta", x: 102, action: #selector(clickBeta))
        betaButton = rebuilt
        rootView.addSubview(rebuilt)
        log.note("rebuilt")
    }

    @objc private func clickVanish() {
        betaButton?.removeFromSuperview()
        betaButton = nil
        log.note("vanished")
    }

    @objc private func toggleWrap() {
        let on = wrapBox.state == .on
        log.note("wrap \(on ? "True" : "False")")
    }

    @objc private func colourChanged() {
        if let selected = popup.titleOfSelectedItem {
            log.note("colour \(selected)")
        }
    }

    @objc private func menuSave() {
        log.note("menu Save")
    }

    @objc private func menuPick() {
        log.note("menu Pick")
    }

    func numberOfRows(in tableView: NSTableView) -> Int {
        rowData.count
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        let id = tableColumn?.identifier ?? NSUserInterfaceItemIdentifier("Item")
        let text = id.rawValue == "Note" ? rowData[row].1 : rowData[row].0
        let cell = NSTableCellView()
        let label = NSTextField(labelWithString: text)
        label.frame = NSRect(x: 2, y: 1, width: 76, height: 18)
        cell.textField = label
        cell.addSubview(label)
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        let row = tableView.selectedRow
        if row >= 0 && row < rowData.count {
            log.note("row \(rowData[row].0)")
        }
    }
}

// Parse CLI args: mac_form <Title> <LogPath> <X> <Y> [--cover] [--no-activate]
let args = CommandLine.arguments
guard args.count >= 5 else {
    fputs("usage: mac_form <Title> <LogPath> <X> <Y> [--cover] [--no-activate]\n", stderr)
    exit(2)
}
let title = args[1]
let logPath = args[2]
let posX = Int(args[3]) ?? 200
let posY = Int(args[4]) ?? 120
let extra = Set(args.dropFirst(5))
let coverMode = extra.contains("--cover")
let noActivate = extra.contains("--no-activate")

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let controller = AppController(
    title: title,
    log: EventLog(path: logPath),
    x: posX,
    y: posY,
    coverMode: coverMode,
    noActivate: noActivate
)
app.delegate = controller
app.run()
