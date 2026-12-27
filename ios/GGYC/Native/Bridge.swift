import Foundation
import Synchronization

/// Rust 返回的一条 JSON。字段少而杂，按名字取，取不到就用默认值。
nonisolated struct JSON: @unchecked Sendable {
    let raw: [String: Any]

    init(_ raw: [String: Any] = [:]) { self.raw = raw }

    init(text: String) {
        raw = (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any] ?? [:]
    }

    static func encode(_ value: [String: Any]) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: value) else { return "{}" }
        return String(decoding: data, as: UTF8.self)
    }

    var kind: String { text("kind") }

    func has(_ key: String) -> Bool { raw[key].map { !($0 is NSNull) } ?? false }

    func text(_ key: String, _ fallback: String = "") -> String {
        switch raw[key] {
        case let value as String: value
        case let value as NSNumber: value.stringValue
        default: fallback
        }
    }

    func number(_ key: String) -> Double? { (raw[key] as? NSNumber)?.doubleValue }
    func int(_ key: String, _ fallback: Int = 0) -> Int { (raw[key] as? NSNumber)?.intValue ?? fallback }
    func long(_ key: String) -> Int64 { (raw[key] as? NSNumber)?.int64Value ?? 0 }
    func bool(_ key: String, _ fallback: Bool = false) -> Bool { (raw[key] as? NSNumber)?.boolValue ?? fallback }
    func object(_ key: String) -> JSON? { (raw[key] as? [String: Any]).map(JSON.init) }
    func objects(_ key: String) -> [JSON] { (raw[key] as? [[String: Any]] ?? []).map(JSON.init) }
    func strings(_ key: String) -> [String] { raw[key] as? [String] ?? [] }
}

nonisolated struct BridgeError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

nonisolated enum Bridge {
    private static let queue = DispatchQueue(label: "io.ggyc.bridge", attributes: .concurrent)
    private static let ids = Mutex<Int64>(0)

    private static func take(_ raw: UnsafeMutablePointer<CChar>) throws -> JSON {
        defer { ggyc_free(raw) }
        let result = JSON(text: String(cString: raw))
        if result.has("error") { throw BridgeError(message: result.text("error")) }
        return result
    }

    private static func background(_ work: @escaping @Sendable () throws -> JSON) async throws -> JSON {
        try await withCheckedThrowingContinuation { done in
            queue.async { done.resume(with: Result(catching: work)) }
        }
    }

    static func open(identity: URL, logs: URL) async throws -> JSON {
        try await background { try take(ggyc_init(identity.path, logs.path)) }
    }

    @MainActor static func request(_ body: [String: Any]) async throws -> JSON {
        let text = JSON.encode(body)
        return try await background { try take(ggyc_call(text)) }
    }

    /// id 隔离每一轮连接，旧画面和解码线程不能操作新会话。
    @discardableResult
    static func action(_ id: Int64, _ kind: String, _ params: [String: Any] = [:]) -> Bool {
        guard id != 0 else { return false }
        var action = params
        action["kind"] = kind
        let text = JSON.encode(["op": "action", "id": id, "action": action])
        return (try? take(ggyc_call(text)))?.bool("accepted") ?? false
    }

    static func close(_ id: Int64) {
        if id != 0 { ggyc_free(ggyc_call(JSON.encode(["op": "close", "id": id]))) }
    }

    /// 运行一个任务直到结束。外层任务被取消时立即关闭原生任务，不等阻塞的 `ggyc_next` 返回，
    /// 否则紧接着发起的任务会被旧任务占着名额。
    @MainActor static func run(
        _ task: [String: Any], started: (Int64) -> Void = { _ in }, event: (JSON) -> Void = { _ in }
    ) async throws -> JSON {
        try Task.checkCancellation()
        let id = ids.withLock { $0 += 1; return $0 }
        _ = try take(ggyc_call(JSON.encode(["op": "start", "id": id, "task": task])))
        defer { close(id) }
        return try await withTaskCancellationHandler {
            started(id)
            while true {
                try Task.checkCancellation()
                let update = try await background { try take(ggyc_next(id)) }
                try Task.checkCancellation()
                switch update.kind {
                case "": continue
                case "done": return update.object("result") ?? JSON()
                case "error": throw BridgeError(message: update.text("message"))
                default: event(update)
                }
            }
        } onCancel: {
            close(id)
        }
    }
}

/// 执行一段操作，失败时给出说明。已取消的任务不再报告，免得影响后来启动的那个。
func attempt(_ failure: (String) -> Void, _ block: () async throws -> Void) async {
    do {
        try await block()
    } catch is CancellationError {
    } catch {
        if !Task.isCancelled { failure(error.localizedDescription) }
    }
}
