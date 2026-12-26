import XCTest
@testable import SpeakSkin

final class MascotMouthTests: XCTestCase {
    func testListeningMouthShapeSilenceStaysClosedAcrossPhases() {
        let silentInputs: [[Float]] = [[], [0.0, 0.05, 0.11], [-0.5, .nan]]
        let phases: [UInt64] = [0, 80, 160, 320, 480]

        for bands in silentInputs {
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, reduceMotion: true), .closed)
            for phaseMs in phases {
                XCTAssertEqual(
                    PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: phaseMs, reduceMotion: false),
                    .closed,
                    "Expected closed mouth during silence for bands=\(bands) phaseMs=\(phaseMs)"
                )
                XCTAssertEqual(
                    PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: phaseMs, reduceMotion: true),
                    .closed,
                    "Expected closed mouth during silence with reduceMotion for bands=\(bands) phaseMs=\(phaseMs)"
                )
            }
        }
    }

    func testListeningMouthShapeSpeechOscillatesAcrossPhases() {
        // Soft / medium speech (0.12 ..< 0.42) oscillates .closed <-> .medium on 160ms half-cycles.
        for bands in [[Float]([0.12]), [Float]([0.05, 0.30, 0.41])] {
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, reduceMotion: false), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 0, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 159, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 160, reduceMotion: false), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 319, reduceMotion: false), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 320, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 480, reduceMotion: false), .medium)
        }

        // Loud / active speech (>= 0.42) oscillates .closed <-> .wide on 160ms half-cycles.
        for bands in [[Float]([0.42]), [Float]([0.1, 0.85, 0.2])] {
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, reduceMotion: false), .wide)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 0, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 159, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 160, reduceMotion: false), .wide)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 319, reduceMotion: false), .wide)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 320, reduceMotion: false), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: bands, phaseMs: 480, reduceMotion: false), .wide)
        }
    }

    func testListeningMouthShapeReduceMotionStaysSteady() {
        let phases: [UInt64] = [0, 160, 320, 480]

        for phaseMs in phases {
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [], phaseMs: phaseMs, reduceMotion: true), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [0.02], phaseMs: phaseMs, reduceMotion: true), .closed)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [0.12], phaseMs: phaseMs, reduceMotion: true), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [0.30], phaseMs: phaseMs, reduceMotion: true), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [0.42], phaseMs: phaseMs, reduceMotion: true), .medium)
            XCTAssertEqual(PixelBiomeSkin.listeningMouthShape(rmsBands: [0.95], phaseMs: phaseMs, reduceMotion: true), .medium)
        }
    }

    func testPixelBiomeSkinRendersPhaseDrivenMouthRects() {
        let layout = SpeakSkinLayout()
        let ox = layout.statusBadge.x + 4.0
        let baseOy = layout.statusBadge.y + 5.0

        func expectedOriginY(phaseMs: UInt64, reduceMotion: Bool) -> Double {
            let bobY = (!reduceMotion && (phaseMs / 240) % 2 == 1) ? -1.0 : 0.0
            return baseOy + bobY
        }

        func hasMouthRect(_ prims: [SpeakDrawPrimitive], x: Double, y: Double, w: Double, h: Double) -> Bool {
            prims.contains { prim in
                if case .fillRect(let px, let py, let pw, let ph, _) = prim {
                    return px == x && py == y && pw == w && ph == h
                }
                return false
            }
        }

        func assertMouth(
            _ shape: PixelBiomeSkin.MascotMouthShape,
            in prims: [SpeakDrawPrimitive],
            phaseMs: UInt64,
            reduceMotion: Bool,
            file: StaticString = #filePath,
            line: UInt = #line
        ) {
            let oy = expectedOriginY(phaseMs: phaseMs, reduceMotion: reduceMotion)
            let isClosed = hasMouthRect(prims, x: ox + 7.0, y: oy + 8.0, w: 2.0, h: 1.0)
            let isMedium = hasMouthRect(prims, x: ox + 7.0, y: oy + 8.0, w: 2.0, h: 2.0)
            let isWide = hasMouthRect(prims, x: ox + 6.0, y: oy + 8.0, w: 4.0, h: 3.0)
            XCTAssertEqual(isClosed, shape == .closed, "closed mismatch at phaseMs=\(phaseMs)", file: file, line: line)
            XCTAssertEqual(isMedium, shape == .medium, "medium mismatch at phaseMs=\(phaseMs)", file: file, line: line)
            XCTAssertEqual(isWide, shape == .wide, "wide mismatch at phaseMs=\(phaseMs)", file: file, line: line)
        }

        let skin = PixelBiomeSkin(biome: .sakuraShrine, reduceMotion: false)
        let phases: [UInt64] = [0, 160, 320, 480]

        for phaseMs in phases {
            // Silent stays closed across all phases.
            let silentPrims = skin.renderPrimitives(
                state: .listening(rmsBands: [0.02, 0.05], elapsedMs: 100, activeTarget: nil),
                layout: layout,
                phaseMs: phaseMs,
                presentation: .full
            )
            assertMouth(.closed, in: silentPrims, phaseMs: phaseMs, reduceMotion: false)

            // Soft speech alternates closed <-> medium.
            let softPrims = skin.renderPrimitives(
                state: .listening(rmsBands: [0.25, 0.10], elapsedMs: 100, activeTarget: nil),
                layout: layout,
                phaseMs: phaseMs,
                presentation: .full
            )
            let expectedSoft: PixelBiomeSkin.MascotMouthShape = ((phaseMs / 160) % 2 == 1) ? .medium : .closed
            assertMouth(expectedSoft, in: softPrims, phaseMs: phaseMs, reduceMotion: false)

            // Loud speech alternates closed <-> wide.
            let loudPrims = skin.renderPrimitives(
                state: .listening(rmsBands: [0.10, 0.70], elapsedMs: 100, activeTarget: nil),
                layout: layout,
                phaseMs: phaseMs,
                presentation: .full
            )
            let expectedLoud: PixelBiomeSkin.MascotMouthShape = ((phaseMs / 160) % 2 == 1) ? .wide : .closed
            assertMouth(expectedLoud, in: loudPrims, phaseMs: phaseMs, reduceMotion: false)
        }

        // reduceMotion -> closed when silent, steady medium when speaking across all phases.
        let reducedSkin = PixelBiomeSkin(biome: .sakuraShrine, reduceMotion: true)
        for phaseMs in phases {
            let reducedSilent = reducedSkin.renderPrimitives(
                state: .listening(rmsBands: [0.02], elapsedMs: 100, activeTarget: nil),
                layout: layout,
                phaseMs: phaseMs,
                presentation: .full
            )
            assertMouth(.closed, in: reducedSilent, phaseMs: phaseMs, reduceMotion: true)

            let reducedLoud = reducedSkin.renderPrimitives(
                state: .listening(rmsBands: [0.95], elapsedMs: 100, activeTarget: nil),
                layout: layout,
                phaseMs: phaseMs,
                presentation: .full
            )
            assertMouth(.medium, in: reducedLoud, phaseMs: phaseMs, reduceMotion: true)
        }
    }
}
