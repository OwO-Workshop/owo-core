import Foundation
import OwoSpeakCore
import OwoSpeakXPC

// Entry point for the isolated `owo-core.xpc` CoreML/ANE transcription worker.
do {
    let coreConfig: SpeakCoreConfig
    do {
        coreConfig = try SpeakCoreConfig.loadLKG() ?? .defaultConfig
    } catch {
        FileHandle.standardError.write(
            Data("Warning: owo-core-xpc failed to load lkg-config.json (\(error)); using defaults.\n".utf8)
        )
        coreConfig = .defaultConfig
    }
    let resolvedModel = CoreMLANEASREngine.resolveInstalledModelURL()
    let engine = try CoreMLANEASREngine(
        computeMode: coreConfig.computeMode,
        modelURL: resolvedModel.url,
        searchedModelPaths: resolvedModel.searchedPaths,
        loadEagerly: false
    )
    let memoryPressureMonitor = SpeakMemoryPressureMonitor {
        engine.unloadModel()
    }
    let worker = SpeakXPCWorker(engine: engine)
    let delegate = SpeakXPCServiceDelegate(worker: worker)
    let listener = NSXPCListener.service()
    listener.delegate = delegate
    // Keep `delegate` and `memoryPressureMonitor` strongly retained (`NSXPCListener.delegate` is weak).
    withExtendedLifetime((delegate, memoryPressureMonitor)) {
        listener.resume()
    }
} catch {
    FileHandle.standardError.write(Data("owo-core-xpc startup failed: \(error)\n".utf8))
    exit(1)
}
