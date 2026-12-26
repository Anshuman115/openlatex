import Foundation
import Darwin

private func consume(_ value: OLWorkerBuffer, limit: Int) throws -> Data {
    guard value.length <= limit, value.length == 0 || value.data != nil else {
        ol_worker_buffer_free(value)
        throw CompileFailure(code: "replyLimit", message: "The native worker exceeded its reply budget.")
    }
    guard let pointer = value.data, value.length > 0 else {
        ol_worker_buffer_free(value)
        return Data()
    }
    return Data(bytesNoCopy: pointer, count: value.length, deallocator: .custom { _, _ in ol_worker_buffer_free(value) })
}

private func requireOK(_ value: OLWorkerBuffer) throws {
    let data = try consume(value, limit: compileMetadataLimit)
    let result = try JSONSerialization.jsonObject(with: data) as? [String: Any]
    if result?["ok"] as? Bool == true { return }
    if let failure = result?["error"] as? [String: String] {
        throw CompileFailure(code: failure["code"] ?? "worker", message: failure["message"] ?? "Worker operation failed.")
    }
    throw CompileFailure(code: "worker", message: "Invalid native worker response.")
}

private final class Coordinator {
    private let lock = NSLock()
    private var owner: UUID?
    private var buildID: String?
    private var worker: OpaquePointer?
    let queue = DispatchQueue(label: "in.openlatex.compile.jobs", qos: .userInitiated)

    func acquire(owner: UUID, buildID: String) -> OpaquePointer? {
        lock.lock()
        defer { lock.unlock() }
        guard self.owner == nil, let worker = ol_worker_create() else { return nil }
        self.owner = owner
        self.buildID = buildID
        self.worker = worker
        return worker
    }

    func cancel(owner: UUID, buildID: String?) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard self.owner == owner, buildID == nil || self.buildID == buildID, let worker else { return false }
        ol_worker_cancel(worker)
        return true
    }

    func release(owner: UUID, job: URL?) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard self.owner == owner else { return false }
        var removed = true
        if let job {
            do { try FileManager.default.removeItem(at: job) }
            catch { removed = false }
        }
        if let worker { ol_worker_destroy(worker) }
        self.worker = nil
        self.owner = nil
        buildID = nil
        return removed
    }
}

private final class Session: NSObject, CompileServiceProtocol {
    let identity = UUID()
    private let coordinator: Coordinator
    private let runtime: URL
    private let manifestHash: String
    weak var connection: NSXPCConnection?

    init(coordinator: Coordinator, runtime: URL, manifestHash: String) {
        self.coordinator = coordinator
        self.runtime = runtime
        self.manifestHash = manifestHash
    }

    func disconnected() { _ = coordinator.cancel(owner: identity, buildID: nil) }

    func cancel(_ buildID: String, withReply reply: @escaping (Bool) -> Void) {
        guard buildID.utf8.count <= 128 else { reply(false); return }
        reply(coordinator.cancel(owner: identity, buildID: buildID))
    }

    func start(_ request: Data, bookmark: Data, withReply reply: @escaping (Data, Data) -> Void) {
        guard request.count <= compileRequestLimit, bookmark.count <= compileBookmarkLimit, !bookmark.isEmpty,
              let header = try? JSONDecoder().decode(CompileHeader.self, from: request),
              header.schemaVersion == 1, !header.buildId.isEmpty, header.buildId.utf8.count <= 128 else {
            reply(failureReply("", "invalidRequest", "Missing or oversized compile request/bookmark."), Data())
            return
        }
        do {
            try request.withUnsafeBytes { bytes in
                try requireOK(ol_worker_validate(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count))
            }
        } catch {
            reply(failureReply(header.buildId, "invalidRequest", error.localizedDescription), Data())
            return
        }
        guard let worker = coordinator.acquire(owner: identity, buildID: header.buildId) else {
            reply(failureReply(header.buildId, "busy", "One compiler job is already active."), Data())
            return
        }
        coordinator.queue.async { [self] in
            var job: URL?
            var unsafeCleanup = false
            defer {
                if !coordinator.release(owner: identity, job: job) {
                    connection?.invalidate()
                    Darwin.exit(70)
                }
            }
            do {
                let destination = try privateJob()
                job = destination
                try copySnapshot(worker: worker, request: request, bookmark: bookmark, job: destination)
                let context: [String: String] = ["jobPath": destination.path, "runtimePath": runtime.path, "runtimeManifestSha256": manifestHash]
                let contextData = try JSONSerialization.data(withJSONObject: context)
                let metadata = try request.withUnsafeBytes { requestBytes in
                    try contextData.withUnsafeBytes { contextBytes in
                        try consume(ol_worker_run(worker, requestBytes.bindMemory(to: UInt8.self).baseAddress, requestBytes.count,
                            contextBytes.bindMemory(to: UInt8.self).baseAddress, contextBytes.count), limit: compileMetadataLimit)
                    }
                }
                let result = try JSONDecoder().decode(CompileReply.self, from: metadata)
                guard result.schemaVersion == 1, result.buildId == header.buildId, result.artifacts.count <= 2 else {
                    throw CompileFailure(code: "invalidReply", message: "The worker returned unrelated build metadata.")
                }
                unsafeCleanup = result.error?.code == "cleanupIncomplete" || result.error?.code == "processInspection"
                var artifacts = Data()
                if result.state == "succeeded" {
                    guard result.error == nil, result.artifacts.first?.mediaType == "application/pdf" else {
                        throw CompileFailure(code: "invalidReply", message: "A successful build must contain the verified PDF.")
                    }
                    for (index, descriptor) in result.artifacts.enumerated() {
                        guard descriptor.size <= UInt64(compileArtifactLimit), artifacts.count <= compileArtifactLimit - Int(descriptor.size) else {
                            throw CompileFailure(code: "replyLimit", message: "Artifact byte budget exceeded.")
                        }
                        let bytes = try consume(ol_worker_artifact_take(worker, index), limit: compileArtifactLimit)
                        let hash = sha256Hex(bytes)
                        guard UInt64(bytes.count) == descriptor.size, hash == descriptor.sha256 else {
                            throw CompileFailure(code: "invalidReply", message: "Artifact hash or byte count failed verification.")
                        }
                        artifacts.append(bytes)
                    }
                } else if !result.artifacts.isEmpty {
                    throw CompileFailure(code: "invalidReply", message: "Failed builds cannot export artifacts.")
                }
                reply(metadata, artifacts)
            } catch let failure as CompileFailure {
                reply(failureReply(header.buildId, failure.code, failure.message), Data())
            } catch {
                reply(failureReply(header.buildId, "service", String(describing: error)), Data())
            }
            if unsafeCleanup {
                connection?.invalidate()
                Darwin.exit(70)
            }
        }
    }

    private func privateJob() throws -> URL {
        let manager = FileManager.default
        let base = try manager.url(for: .cachesDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        let jobs = base.appendingPathComponent("compile-jobs", isDirectory: true)
        try manager.createDirectory(at: jobs, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        guard jobs.resolvingSymlinksInPath().path == jobs.standardizedFileURL.path else {
            throw CompileFailure(code: "unsafeJob", message: "The private job root contains a link.")
        }
        for previous in try manager.contentsOfDirectory(at: jobs, includingPropertiesForKeys: nil) {
            guard UUID(uuidString: previous.lastPathComponent) != nil else {
                throw CompileFailure(code: "unsafeJob", message: "The service job root contains an unexpected entry.")
            }
            try manager.removeItem(at: previous)
        }
        let job = jobs.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try manager.createDirectory(at: job, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        return job.resolvingSymlinksInPath()
    }

    private func copySnapshot(worker: OpaquePointer, request: Data, bookmark: Data, job: URL) throws {
        var stale = false
        let source = try URL(resolvingBookmarkData: bookmark, options: [.withSecurityScope, .withoutUI], relativeTo: nil, bookmarkDataIsStale: &stale)
        guard !stale, source.isFileURL, source.startAccessingSecurityScopedResource() else {
            throw CompileFailure(code: "bookmark", message: "The immutable input's read-only security scope is unavailable or stale.")
        }
        defer { source.stopAccessingSecurityScopedResource() }
        let values = try source.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        guard values.isDirectory == true, values.isSymbolicLink != true else {
            throw CompileFailure(code: "bookmark", message: "The input bookmark must identify a regular immutable staged folder.")
        }
        let sourceBytes = Data(source.path.utf8)
        let jobBytes = Data(job.path.utf8)
        try request.withUnsafeBytes { requestBuffer in
            try sourceBytes.withUnsafeBytes { sourceBuffer in
                try jobBytes.withUnsafeBytes { jobBuffer in
                    try requireOK(ol_worker_stage(worker, requestBuffer.bindMemory(to: UInt8.self).baseAddress, requestBuffer.count,
                        sourceBuffer.bindMemory(to: UInt8.self).baseAddress, sourceBuffer.count,
                        jobBuffer.bindMemory(to: UInt8.self).baseAddress, jobBuffer.count))
                }
            }
        }
    }
}

private final class ListenerDelegate: NSObject, NSXPCListenerDelegate {
    let coordinator = Coordinator()
    let team: String
    let runtime: URL
    let manifestHash: String

    init(bundle: Bundle) throws {
        team = try configuredTeam(bundle)
        try requireSandboxedService(team: team)
        guard let resources = bundle.resourceURL,
              let digest = bundle.object(forInfoDictionaryKey: "OpenLaTeXRuntimeManifestSHA256") as? String,
              digest.range(of: "^[0-9a-f]{64}$", options: .regularExpression) != nil else {
            throw CompileFailure(code: "runtime", message: "The signed bundle has no fixed approved runtime manifest.")
        }
        let fixed = resources.appendingPathComponent("Runtime", isDirectory: true).standardizedFileURL
        guard fixed.resolvingSymlinksInPath() == fixed else { throw CompileFailure(code: "runtime", message: "The fixed bundled runtime cannot be a link.") }
        runtime = fixed
        manifestHash = digest
    }

    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection connection: NSXPCConnection) -> Bool {
        guard authenticate(connection, identifier: "in.openlatex.desktop", team: team) else { return false }
        let session = Session(coordinator: coordinator, runtime: runtime, manifestHash: manifestHash)
        session.connection = connection
        connection.exportedInterface = NSXPCInterface(with: CompileServiceProtocol.self)
        connection.exportedObject = session
        connection.invalidationHandler = { [weak session] in session?.disconnected() }
        connection.interruptionHandler = { [weak session] in session?.disconnected() }
        connection.resume()
        return true
    }
}

@main
struct CompileServiceMain {
    static func main() {
        do {
            let delegate = try ListenerDelegate(bundle: .main)
            let listener = NSXPCListener.service()
            listener.delegate = delegate
            withExtendedLifetime(delegate) {
                listener.resume()
                dispatchMain()
            }
        } catch { Darwin.exit(78) }
    }
}
