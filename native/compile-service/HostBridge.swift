import Foundation

public struct NativeCompileOutput {
    public let metadata: Data
    public let artifacts: [Data]
}

public final class NativeCompileClient {
    private let connection: NSXPCConnection
    private let pendingLock = NSLock()
    private var pending: String?

    public init(teamID: String) throws {
        guard teamID.range(of: "^[A-Z0-9]{10}$", options: .regularExpression) != nil else {
            throw CompileFailure(code: "signingConfiguration", message: "The configured signing TeamID is required.")
        }
        connection = NSXPCConnection(serviceName: compileServiceIdentifier)
        connection.setCodeSigningRequirement(signingRequirement(identifier: compileServiceIdentifier, team: teamID))
        connection.remoteObjectInterface = NSXPCInterface(with: CompileServiceProtocol.self)
        connection.resume()
    }

    deinit { connection.invalidate() }

    public static func readonlySnapshotBookmark(_ stagedFolder: URL) throws -> Data {
        let values = try stagedFolder.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        guard stagedFolder.isFileURL, values.isDirectory == true, values.isSymbolicLink != true else {
            throw CompileFailure(code: "invalidSnapshot", message: "A parent-created immutable staged input folder is required.")
        }
        let bookmark = try stagedFolder.bookmarkData(options: [.withSecurityScope, .securityScopeAllowOnlyReadAccess], includingResourceValuesForKeys: nil, relativeTo: nil)
        guard bookmark.count <= compileBookmarkLimit else { throw CompileFailure(code: "requestLimit", message: "Snapshot bookmark exceeded its byte budget.") }
        return bookmark
    }

    public func start(request: Data, readonlyBookmark: Data, timeout: TimeInterval = 130) throws -> NativeCompileOutput {
        guard !Thread.isMainThread else { throw CompileFailure(code: "thread", message: "Synchronous compilation must run on a background thread.") }
        guard request.count <= compileRequestLimit, !readonlyBookmark.isEmpty, readonlyBookmark.count <= compileBookmarkLimit,
              timeout.isFinite, timeout >= 1, timeout <= 150,
              let header = try? JSONDecoder().decode(CompileHeader.self, from: request),
              header.schemaVersion == 1, !header.buildId.isEmpty, header.buildId.utf8.count <= 128 else {
            throw CompileFailure(code: "requestLimit", message: "Unsupported or oversized compile request, bookmark, or timeout.")
        }
        pendingLock.lock()
        guard pending == nil else { pendingLock.unlock(); throw CompileFailure(code: "busy", message: "This connection already has an active compile request.") }
        pending = header.buildId
        pendingLock.unlock()
        defer { pendingLock.lock(); pending = nil; pendingLock.unlock() }
        let waiter = ReplyWaiter()
        guard let proxy = connection.remoteObjectProxyWithErrorHandler({ error in waiter.finish(.failure(error)) }) as? CompileServiceProtocol else {
            throw CompileFailure(code: "connection", message: "The authenticated compile service proxy is unavailable.")
        }
        proxy.start(request, bookmark: readonlyBookmark) { metadata, payload in
            do {
                guard metadata.count <= compileMetadataLimit, payload.count <= compileArtifactLimit else {
                    throw CompileFailure(code: "replyLimit", message: "The XPC reply exceeded its metadata or artifact budget.")
                }
                let reply = try JSONDecoder().decode(CompileReply.self, from: metadata)
                guard reply.schemaVersion == 1, reply.buildId == header.buildId, ["succeeded", "failed", "cancelled"].contains(reply.state), reply.artifacts.count <= 2 else {
                    throw CompileFailure(code: "invalidReply", message: "The XPC reply does not match the requested build.")
                }
                var offset = 0
                var artifacts: [Data] = []
                artifacts.reserveCapacity(reply.artifacts.count)
                for artifact in reply.artifacts {
                    guard artifact.size <= UInt64(compileArtifactLimit), Int(artifact.size) <= payload.count - offset else {
                        throw CompileFailure(code: "invalidReply", message: "The artifact framing is invalid.")
                    }
                    let bytes = payload[offset..<(offset + Int(artifact.size))]
                    let hash = sha256Hex(bytes)
                    guard hash == artifact.sha256 else { throw CompileFailure(code: "invalidReply", message: "The artifact SHA-256 failed verification.") }
                    artifacts.append(bytes)
                    offset += bytes.count
                }
                guard offset == payload.count,
                      (reply.state == "succeeded" && reply.error == nil && reply.artifacts.first?.mediaType == "application/pdf") ||
                      (reply.state != "succeeded" && reply.artifacts.isEmpty && reply.error != nil) else {
                    throw CompileFailure(code: "invalidReply", message: "The result state and exported artifacts disagree.")
                }
                waiter.finish(.success(NativeCompileOutput(metadata: metadata, artifacts: artifacts)))
            } catch { waiter.finish(.failure(error)) }
        }
        guard waiter.semaphore.wait(timeout: .now() + timeout) == .success else {
            _ = try? cancel(buildID: header.buildId, timeout: 3)
            connection.invalidate()
            throw CompileFailure(code: "timeout", message: "The XPC compile reply timed out; cancellation was requested and the connection invalidated.")
        }
        return try waiter.take()
    }

    @discardableResult
    public func cancel(buildID: String, timeout: TimeInterval = 3) throws -> Bool {
        guard !Thread.isMainThread, !buildID.isEmpty, buildID.utf8.count <= 128, timeout.isFinite, timeout > 0, timeout <= 5 else {
            throw CompileFailure(code: "invalidCancellation", message: "Cancellation requires a bounded background-thread call and exact build ID.")
        }
        let waiter = CancelWaiter()
        guard let proxy = connection.remoteObjectProxyWithErrorHandler({ error in waiter.finish(.failure(error)) }) as? CompileServiceProtocol else {
            throw CompileFailure(code: "connection", message: "The authenticated compile service proxy is unavailable.")
        }
        proxy.cancel(buildID) { accepted in waiter.finish(.success(accepted)) }
        guard waiter.semaphore.wait(timeout: .now() + timeout) == .success else {
            throw CompileFailure(code: "cancelTimeout", message: "The compile service did not acknowledge cancellation in time.")
        }
        return try waiter.take()
    }
}

private final class ReplyWaiter {
    let semaphore = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var value: Result<NativeCompileOutput, Error>?
    func finish(_ value: Result<NativeCompileOutput, Error>) {
        lock.lock()
        defer { lock.unlock() }
        guard self.value == nil else { return }
        self.value = value
        semaphore.signal()
    }
    func take() throws -> NativeCompileOutput {
        lock.lock()
        defer { lock.unlock() }
        guard let value else { throw CompileFailure(code: "connection", message: "No XPC result is available.") }
        return try value.get()
    }
}

private final class CancelWaiter {
    let semaphore = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var value: Result<Bool, Error>?
    func finish(_ value: Result<Bool, Error>) {
        lock.lock()
        defer { lock.unlock() }
        guard self.value == nil else { return }
        self.value = value
        semaphore.signal()
    }
    func take() throws -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard let value else { throw CompileFailure(code: "connection", message: "No cancellation result is available.") }
        return try value.get()
    }
}
