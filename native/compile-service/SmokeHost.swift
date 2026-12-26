import Foundation
import Darwin

@main
struct CompileSmokeHost {
    static func main() {
        guard CommandLine.arguments.count == 6 || CommandLine.arguments.count == 7 else {
            fputs("usage: signed-smoke-host request.json immutable-snapshot fresh-output expected-state team-id [cancel-after-seconds]\n", stderr)
            exit(64)
        }
        guard Bundle.main.bundleIdentifier == "in.openlatex.desktop" else {
            fputs("The smoke host must be packaged and Apple-signed as in.openlatex.desktop with the unchanged sandboxed XPC service nested in Contents/XPCServices.\n", stderr)
            exit(78)
        }
        let arguments = CommandLine.arguments
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                let requestURL = URL(fileURLWithPath: arguments[1])
                guard (try requestURL.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? Int.max) <= compileRequestLimit else {
                    throw CompileFailure(code: "requestLimit", message: "Smoke request exceeds its byte budget.")
                }
                let request = try Data(contentsOf: requestURL)
                let header = try JSONDecoder().decode(CompileHeader.self, from: request)
                let snapshot = URL(fileURLWithPath: arguments[2], isDirectory: true)
                let output = URL(fileURLWithPath: arguments[3], isDirectory: true)
                guard !FileManager.default.fileExists(atPath: output.path) else {
                    throw CompileFailure(code: "output", message: "Smoke output must be a fresh directory.")
                }
                let client = try NativeCompileClient(teamID: arguments[5])
                let bookmark = try NativeCompileClient.readonlySnapshotBookmark(snapshot)
                if arguments.count == 7 {
                    guard let delay = Double(arguments[6]), delay.isFinite, delay >= 0, delay < 120 else {
                        throw CompileFailure(code: "cancellation", message: "Cancellation delay must be between zero and 120 seconds.")
                    }
                    DispatchQueue.global().asyncAfter(deadline: .now() + delay) {
                        do {
                            if try client.cancel(buildID: header.buildId) == false { fputs("Cancellation arrived before or after the active build; this run does not prove cancellation.\n", stderr) }
                        } catch { fputs("Cancellation failed: \(error)\n", stderr) }
                    }
                }
                let result = try client.start(request: request, readonlyBookmark: bookmark)
                let reply = try JSONDecoder().decode(CompileReply.self, from: result.metadata)
                try FileManager.default.createDirectory(at: output, withIntermediateDirectories: false)
                try result.metadata.write(to: output.appendingPathComponent("result.json"), options: .atomic)
                for (index, bytes) in result.artifacts.enumerated() {
                    let artifact = reply.artifacts[index]
                    let basename = URL(fileURLWithPath: artifact.path).lastPathComponent
                    guard basename == artifact.path, !basename.hasPrefix(".") else {
                        throw CompileFailure(code: "artifact", message: "Invalid artifact basename.")
                    }
                    try bytes.write(to: output.appendingPathComponent(basename), options: .withoutOverwriting)
                }
                guard reply.state == arguments[4] else {
                    throw CompileFailure(code: "unexpectedState", message: "Expected \(arguments[4]), observed \(reply.state); inspect result.json.")
                }
                print("Observed \(reply.state); containmentQualified=\(reply.containmentQualified). A matching result is not a resource/access-boundary qualification.")
                exit(0)
            } catch {
                fputs("Signed XPC smoke failed: \(error)\n", stderr)
                exit(1)
            }
        }
        dispatchMain()
    }
}
