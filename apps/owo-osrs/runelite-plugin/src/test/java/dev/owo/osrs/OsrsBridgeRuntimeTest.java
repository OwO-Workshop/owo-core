package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.constsexp.ConstsExpPlugin;
import com.google.gson.JsonArray;
import com.google.gson.JsonObject;
import java.awt.Color;
import java.awt.Frame;
import java.awt.Graphics2D;
import java.awt.Image;
import java.awt.Rectangle;
import java.awt.image.BufferedImage;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermissions;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executors;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;
import java.util.function.IntConsumer;
import java.util.function.IntSupplier;
import java.util.function.Supplier;
import net.runelite.client.ui.ContainableFrame;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

final class OsrsBridgeRuntimeTest {
    private static final class RecordingFrameAdapter implements FrameAdapter {
        Rectangle bounds = new Rectangle(0, 0, 765, 503);
        boolean alwaysOnTop = false;
        int extendedState = Frame.NORMAL;
        ContainableFrame.Mode containedMode = ContainableFrame.Mode.ALWAYS;
        final AtomicInteger clearAlwaysOnTopCalls = new AtomicInteger();
        final AtomicInteger restoreContainedModeCalls = new AtomicInteger();
        final AtomicInteger windowClosingCalls = new AtomicInteger();
        final CountDownLatch undockedLatch = new CountDownLatch(1);
        final CountDownLatch closingLatch = new CountDownLatch(1);

        @Override
        public Rectangle getBounds() {
            return new Rectangle(bounds);
        }

        @Override
        public void setBounds(Rectangle b) {
            bounds = new Rectangle(b);
        }

        @Override
        public boolean isAlwaysOnTop() {
            return alwaysOnTop;
        }

        @Override
        public void setAlwaysOnTop(boolean value) {
            alwaysOnTop = value;
            if (!value) {
                clearAlwaysOnTopCalls.incrementAndGet();
                undockedLatch.countDown();
            }
        }

        @Override
        public int getExtendedState() {
            return extendedState;
        }

        @Override
        public void setExtendedState(int state) {
            extendedState = state;
        }

        @Override
        public void toFront() {
        }

        @Override
        public void toBack() {
        }

        @Override
        public ContainableFrame.Mode getContainedInScreen() {
            return containedMode;
        }

        @Override
        public void setContainedInScreen(ContainableFrame.Mode mode) {
            containedMode = mode;
            if (mode == ContainableFrame.Mode.ALWAYS) {
                restoreContainedModeCalls.incrementAndGet();
            }
        }

        @Override
        public void dispatchWindowClosing() {
            windowClosingCalls.incrementAndGet();
            closingLatch.countDown();
        }
    }

    private static final class TestHost implements OsrsBridgeRuntime.Host {
        Supplier<FrameAdapter> frameSupplier = () -> null;
        Consumer<Runnable> edtLater = Runnable::run;
        Consumer<Runnable> edtSync = Runnable::run;
        Runnable detach = () -> {};
        Consumer<Consumer<Image>> frameCapture = cb -> cb.accept(null);
        Supplier<Iterable<?>> plugins = Collections::emptyList;
        BridgeStdioTransport.ConnectionFactory connectionFactory;
        Consumer<Duration> clientShutdown = d -> {};
        IntConsumer exit = c -> {};
        ScheduledExecutorService scheduler;
        Path capturesRoot;
        IntSupplier primaryDisplayHeight = () -> 1080;
        long pid = 7777L;

        @Override
        public FrameAdapter resolveFrameAdapter() {
            return frameSupplier.get();
        }

        @Override
        public void runOnEdtLater(Runnable task) {
            edtLater.accept(task);
        }

        @Override
        public void runOnEdtSync(Runnable task) {
            edtSync.accept(task);
        }

        @Override
        public void detachInteractionListeners() {
            detach.run();
        }

        @Override
        public void requestNextFrame(Consumer<Image> callback) {
            frameCapture.accept(callback);
        }

        @Override
        public Iterable<?> enabledPlugins() {
            return plugins.get();
        }

        @Override
        public BridgeStdioTransport.ConnectionFactory connectionFactory() {
            return connectionFactory;
        }

        @Override
        public void dispatchClientShutdown(Duration timeout) {
            clientShutdown.accept(timeout);
        }

        @Override
        public void exitProcess(int exitCode) {
            exit.accept(exitCode);
        }

        @Override
        public ScheduledExecutorService scheduler() {
            return scheduler;
        }

        @Override
        public Path capturesRoot() {
            return capturesRoot;
        }

        @Override
        public IntSupplier primaryDisplayHeightSupplier() {
            return primaryDisplayHeight;
        }

        @Override
        public long stageCoalesceDelayMs() {
            return 0L;
        }

        @Override
        public long notificationDebounceMs() {
            return 0L;
        }

        @Override
        public long pid() {
            return pid;
        }
    }

    private static final class PipeSession implements AutoCloseable {
        final PipedOutputStream clientToServer = new PipedOutputStream();
        final PipedInputStream serverRead;
        final PipedOutputStream serverToClient = new PipedOutputStream();
        final PipedInputStream clientRead;
        final AtomicBoolean clientClosed = new AtomicBoolean(false);

        PipeSession() throws IOException {
            serverRead = new PipedInputStream(clientToServer, 64 * 1024);
            clientRead = new PipedInputStream(serverToClient, 64 * 1024);
        }

        BridgeStdioTransport.ChildConnection asClientConnection() {
            return new BridgeStdioTransport.ChildConnection() {
                @Override
                public InputStream input() {
                    return clientRead;
                }

                @Override
                public OutputStream output() {
                    return clientToServer;
                }

                @Override
                public void close() {
                    if (clientClosed.compareAndSet(false, true)) {
                        closeQuietly(clientToServer);
                        closeQuietly(clientRead);
                    }
                }
            };
        }

        void completeHandshake() throws IOException {
            JsonObject hello = OwoCtlFrameCodec.readFrame(serverRead);
            assertNotNull(hello, "expected hello request");
            assertEquals("hello", hello.get("method").getAsString());
            sendOkRes(serverToClient, hello.get("id").getAsLong(), new JsonObject());

            JsonObject watch = OwoCtlFrameCodec.readFrame(serverRead);
            assertNotNull(watch, "expected state.watch request");
            assertEquals("state.watch", watch.get("method").getAsString());
            JsonObject watchRes = new JsonObject();
            watchRes.addProperty("subscribed", true);
            watchRes.add("snapshot", new JsonArray());
            sendOkRes(serverToClient, watch.get("id").getAsLong(), watchRes);

            JsonObject sub = OwoCtlFrameCodec.readFrame(serverRead);
            assertNotNull(sub, "expected events.subscribe request");
            assertEquals("events.subscribe", sub.get("method").getAsString());
            sendOkRes(serverToClient, sub.get("id").getAsLong(), new JsonObject());
        }

        void sendStageUpdate(JsonObject payload) throws IOException {
            JsonObject params = new JsonObject();
            params.addProperty("service_id", "mux");
            params.addProperty("key", "mux.stage");
            params.add("payload", payload);
            JsonObject frame = new JsonObject();
            frame.addProperty("type", "notify");
            frame.addProperty("method", "state.delta");
            frame.add("params", params);
            OwoCtlFrameCodec.writeFrame(serverToClient, frame);
        }

        void sendEvent(String topic, JsonObject payload) throws IOException {
            JsonObject params = new JsonObject();
            params.addProperty("topic", topic);
            params.addProperty("source_service", "osrs");
            params.add("payload", payload);
            JsonObject frame = new JsonObject();
            frame.addProperty("type", "notify");
            frame.addProperty("method", "events.emit");
            frame.add("params", params);
            OwoCtlFrameCodec.writeFrame(serverToClient, frame);
        }

        void dropServerSide() {
            closeQuietly(serverToClient);
        }

        @Override
        public void close() {
            closeQuietly(serverToClient);
            closeQuietly(serverRead);
            closeQuietly(clientToServer);
            closeQuietly(clientRead);
        }
    }

    @Test
    void forceCloseFollowedByShutdownHookAndStopTearsDownExactlyOnce(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);

        RecordingFrameAdapter frame = new RecordingFrameAdapter();
        AtomicInteger frameSupplierCalls = new AtomicInteger();
        AtomicInteger detachCalls = new AtomicInteger();
        AtomicInteger edtSyncCalls = new AtomicInteger();
        AtomicInteger clientShutdownCalls = new AtomicInteger();
        AtomicReference<Duration> shutdownTimeout = new AtomicReference<>();
        AtomicInteger exitCalls = new AtomicInteger();
        CompletableFuture<Integer> exitCode = new CompletableFuture<>();
        ConstsExpPlugin constsExp = new ConstsExpPlugin();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();

        try (PipeSession session = new PipeSession()) {
            AtomicBoolean opened = new AtomicBoolean(false);
            TestHost host = new TestHost();
            host.frameSupplier = () -> {
                frameSupplierCalls.incrementAndGet();
                return frame;
            };
            host.edtSync = r -> {
                edtSyncCalls.incrementAndGet();
                r.run();
            };
            host.detach = detachCalls::incrementAndGet;
            host.plugins = () -> Collections.singletonList(constsExp);
            host.connectionFactory = () -> {
                if (!opened.compareAndSet(false, true)) {
                    throw new IOException("only one session expected");
                }
                return session.asClientConnection();
            };
            host.clientShutdown = timeout -> {
                assertFalse(
                    Thread.currentThread().isInterrupted(),
                    "ClientShutdown hook must not run with spurious thread interrupt flag set"
                );
                clientShutdownCalls.incrementAndGet();
                shutdownTimeout.set(timeout);
            };
            host.exit = code -> {
                exitCalls.incrementAndGet();
                exitCode.complete(code);
            };
            host.scheduler = scheduler;
            host.capturesRoot = capturesRoot;

            OsrsBridgeRuntime runtime = new OsrsBridgeRuntime(host);
            assertEquals(OsrsBridgeRuntime.State.STOPPED, runtime.getState());
            assertFalse(runtime.isRunning());
            assertFalse(runtime.isConnected());

            runtime.start("LOGGED_IN", 330);
            session.completeHandshake();

            // Drain initial connected bridge_state.
            JsonObject connectedFrame = readServiceCall(session.serverRead, "bridge_state");
            assertTrue(callArgs(connectedFrame).get("bridge_connected").getAsBoolean());
            assertTrue(constsExp.soundMuted, "chimes must mute on connect");
            assertEquals(OsrsBridgeRuntime.State.RUNNING_CONNECTED, runtime.getState());
            assertTrue(runtime.isRunning());
            assertTrue(runtime.isConnected());

            // Dock the frame before force close.
            session.sendStageUpdate(dockedStagePayload("top_left_logical", 100, 120, 800, 600, null));
            JsonObject dockedFrame = readServiceCall(session.serverRead, "bridge_state");
            assertTrue(callArgs(dockedFrame).get("docked").getAsBoolean());
            assertTrue(frame.alwaysOnTop);
            assertEquals(ContainableFrame.Mode.NEVER, frame.containedMode);

            int supplierCallsBeforeClose = frameSupplierCalls.get();

            // Deliver osrs.cmd.close { "force": true }, then simulate JVM shutdown hook AND runtime.stop().
            JsonObject closePayload = new JsonObject();
            closePayload.addProperty("force", true);
            session.sendEvent(BridgeStdioTransport.TOPIC_CMD_CLOSE, closePayload);

            assertEquals(Integer.valueOf(0), exitCode.get(5, TimeUnit.SECONDS));
            runtime.stop(OsrsBridgeRuntime.StopReason.JVM_SHUTDOWN_HOOK);
            runtime.stop();

            // Drain every remaining frame from the pipe until clean EOF; expect strictly ONE disconnect frame.
            List<JsonObject> postCloseFrames = new ArrayList<>();
            while (true) {
                JsonObject f = OwoCtlFrameCodec.readFrame(session.serverRead);
                if (f == null) {
                    break;
                }
                postCloseFrames.add(f);
            }
            assertEquals(
                1,
                postCloseFrames.size(),
                "force close + JVM shutdown hook + stop() must emit strictly 1 disconnect frame, got: " + postCloseFrames
            );
            JsonObject discArgs = callArgs(postCloseFrames.get(0));
            assertFalse(discArgs.get("bridge_connected").getAsBoolean());
            assertFalse(discArgs.get("docked").getAsBoolean());
            assertFalse(discArgs.has("running"), "disconnect frame must omit running");
            assertFalse(discArgs.has("pid"), "disconnect frame must omit pid");

            assertFalse(constsExp.soundMuted, "chimes must be restored");
            assertFalse(frame.alwaysOnTop, "frame must be undocked");
            assertEquals(ContainableFrame.Mode.ALWAYS, frame.containedMode, "saved ContainableFrame.Mode must restore");
            assertEquals(1, frame.clearAlwaysOnTopCalls.get(), "releaseAndRestoreNow must clear alwaysOnTop once");
            assertEquals(1, frame.restoreContainedModeCalls.get(), "saved Mode must restore once");
            assertEquals(
                1,
                frameSupplierCalls.get() - supplierCallsBeforeClose,
                "releaseAndRestoreNow must run strictly once across force close + shutdown hook + stop()"
            );
            assertEquals(1, edtSyncCalls.get(), "EDT sync teardown must run once");
            assertEquals(1, detachCalls.get(), "interaction listeners must detach once");
            assertEquals(1, clientShutdownCalls.get(), "ClientShutdown hook must fire once");
            assertEquals(Duration.ofSeconds(2), shutdownTimeout.get());
            assertEquals(1, exitCalls.get(), "exit hook must fire once");

            assertEquals(OsrsBridgeRuntime.State.STOPPED, runtime.getState());
            assertFalse(runtime.isRunning());
            assertFalse(runtime.isConnected());
            assertFalse(runtime.transport.isRunning(), "transport must be stopped");
            assertTrue(runtime.dockController.isShutdown(), "dockController must be shut down");
            assertTrue(runtime.screenshotHandler.isShutdown(), "screenshotHandler must be shut down");
            assertTrue(runtime.alertForwarder.isShutdown(), "alertForwarder must be shut down");
            assertTrue(scheduler.isShutdown(), "scheduler must be shut down");
        } finally {
            scheduler.shutdownNow();
        }
    }

    @Test
    void jvmShutdownHookShutsDownAllExecutorsAndRunsOffEdtOnce(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);

        RecordingFrameAdapter frame = new RecordingFrameAdapter();
        AtomicInteger edtSyncCalls = new AtomicInteger();
        AtomicInteger detachCalls = new AtomicInteger();
        AtomicInteger clientShutdownCalls = new AtomicInteger();
        AtomicInteger exitCalls = new AtomicInteger();
        ConstsExpPlugin constsExp = new ConstsExpPlugin();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();

        try (PipeSession session = new PipeSession()) {
            AtomicBoolean opened = new AtomicBoolean(false);
            TestHost host = new TestHost();
            host.frameSupplier = () -> frame;
            host.edtSync = r -> {
                edtSyncCalls.incrementAndGet();
                r.run();
            };
            host.detach = detachCalls::incrementAndGet;
            host.plugins = () -> Collections.singletonList(constsExp);
            host.connectionFactory = () -> {
                if (!opened.compareAndSet(false, true)) {
                    throw new IOException("stop");
                }
                return session.asClientConnection();
            };
            host.clientShutdown = d -> clientShutdownCalls.incrementAndGet();
            host.exit = c -> exitCalls.incrementAndGet();
            host.scheduler = scheduler;
            host.capturesRoot = capturesRoot;

            OsrsBridgeRuntime runtime = new OsrsBridgeRuntime(host);
            runtime.start();
            session.completeHandshake();
            readServiceCall(session.serverRead, "bridge_state");

            session.sendStageUpdate(dockedStagePayload("top_left_logical", 10, 20, 800, 600, null));
            readServiceCall(session.serverRead, "bridge_state");
            assertTrue(frame.alwaysOnTop);

            runtime.stop(OsrsBridgeRuntime.StopReason.JVM_SHUTDOWN_HOOK);
            runtime.stop(OsrsBridgeRuntime.StopReason.PLUGIN_SHUTDOWN);

            JsonObject disc = readServiceCall(session.serverRead, "bridge_state");
            assertFalse(callArgs(disc).get("bridge_connected").getAsBoolean());
            assertNull(OwoCtlFrameCodec.readFrame(session.serverRead), "expected EOF after single disconnect");

            assertFalse(constsExp.soundMuted);
            assertFalse(frame.alwaysOnTop);
            assertEquals(ContainableFrame.Mode.ALWAYS, frame.containedMode);
            assertEquals(0, edtSyncCalls.get(), "JVM shutdown hook must release off-EDT to avoid exit deadlock");
            assertEquals(0, detachCalls.get(), "JVM shutdown hook skips Swing listener detach");
            assertEquals(0, clientShutdownCalls.get());
            assertEquals(0, exitCalls.get());
            assertFalse(runtime.transport.isRunning());
            assertTrue(runtime.dockController.isShutdown());
            assertTrue(runtime.screenshotHandler.isShutdown());
            assertTrue(runtime.alertForwarder.isShutdown());
            assertTrue(scheduler.isShutdown());
        } finally {
            scheduler.shutdownNow();
        }
    }

    @Test
    void gracefulClosePreservesChimesWhileConnectedAndRestoresOnActualShutdown(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);

        RecordingFrameAdapter frame = new RecordingFrameAdapter();
        AtomicInteger clientShutdownCalls = new AtomicInteger();
        AtomicInteger exitCalls = new AtomicInteger();
        ConstsExpPlugin constsExp = new ConstsExpPlugin();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();

        try (PipeSession session = new PipeSession()) {
            AtomicBoolean opened = new AtomicBoolean(false);
            TestHost host = new TestHost();
            host.frameSupplier = () -> frame;
            host.plugins = () -> Collections.singletonList(constsExp);
            host.connectionFactory = () -> {
                if (!opened.compareAndSet(false, true)) {
                    throw new IOException("stop");
                }
                return session.asClientConnection();
            };
            host.clientShutdown = d -> clientShutdownCalls.incrementAndGet();
            host.exit = c -> exitCalls.incrementAndGet();
            host.scheduler = scheduler;
            host.capturesRoot = capturesRoot;

            OsrsBridgeRuntime runtime = new OsrsBridgeRuntime(host);
            runtime.start();
            session.completeHandshake();
            readServiceCall(session.serverRead, "bridge_state");

            session.sendStageUpdate(dockedStagePayload("top_left_logical", 50, 60, 800, 600, null));
            readServiceCall(session.serverRead, "bridge_state");
            assertTrue(constsExp.soundMuted);
            assertTrue(frame.alwaysOnTop);

            // Send graceful close (force = false).
            JsonObject closePayload = new JsonObject();
            closePayload.addProperty("force", false);
            session.sendEvent(BridgeStdioTransport.TOPIC_CMD_CLOSE, closePayload);

            assertTrue(frame.closingLatch.await(3, TimeUnit.SECONDS), "expected dispatchWindowClosing");
            assertEquals(1, frame.windowClosingCalls.get());
            assertFalse(frame.alwaysOnTop);
            assertEquals(1, frame.clearAlwaysOnTopCalls.get(), "must not redundantly clear alwaysOnTop");
            assertEquals(ContainableFrame.Mode.ALWAYS, frame.containedMode);
            assertTrue(
                constsExp.soundMuted,
                "graceful close must NOT prematurely restore chimes while still connected"
            );
            assertEquals(OsrsBridgeRuntime.State.RUNNING_CONNECTED, runtime.getState());
            assertTrue(runtime.isRunning());
            assertTrue(runtime.isConnected());
            assertEquals(0, clientShutdownCalls.get());
            assertEquals(0, exitCalls.get());

            // Simulate user confirming RuneLite exit -> shutDown() restores chimes once.
            runtime.stop(OsrsBridgeRuntime.StopReason.PLUGIN_SHUTDOWN);
            assertFalse(constsExp.soundMuted, "actual shutdown must restore chimes");
        } finally {
            scheduler.shutdownNow();
        }
    }

    @Test
    void assembledEndToEndConnectDockAlertScreenshotJailAndReconnect(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path validOutFile = capturesRoot.resolve("osrs-e2e-shot.png");
        Files.createFile(validOutFile, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")));

        BufferedImage syntheticFrame = new BufferedImage(48, 32, BufferedImage.TYPE_INT_ARGB);
        Graphics2D g = syntheticFrame.createGraphics();
        g.setColor(new Color(0x33, 0x99, 0x66));
        g.fillRect(0, 0, 48, 32);
        g.dispose();

        RecordingFrameAdapter frame = new RecordingFrameAdapter();
        ConstsExpPlugin constsExp = new ConstsExpPlugin();
        AtomicInteger captureRequesterCalls = new AtomicInteger();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();

        BlockingQueue<PipeSession> sessions = new LinkedBlockingQueue<>();
        PipeSession session1 = new PipeSession();
        PipeSession session2 = new PipeSession();
        sessions.add(session1);
        sessions.add(session2);

        OsrsBridgeRuntime runtime = null;
        try {
            TestHost host = new TestHost();
            host.frameSupplier = () -> frame;
            host.frameCapture = cb -> {
                captureRequesterCalls.incrementAndGet();
                cb.accept(syntheticFrame);
            };
            host.plugins = () -> Collections.singletonList(constsExp);
            host.connectionFactory = () -> {
                PipeSession next = sessions.poll();
                if (next == null) {
                    throw new IOException("no more test sessions");
                }
                return next.asClientConnection();
            };
            host.scheduler = scheduler;
            host.capturesRoot = capturesRoot;
            host.pid = 8888L;

            runtime = new OsrsBridgeRuntime(host);
            runtime.start("LOGGED_IN", 420);

            // --- Session 1: Handshake -> Dock (cocoa_bottom_left) -> Alert -> Clear -> Screenshot Jail & Valid ---
            session1.completeHandshake();
            JsonObject initialState = readServiceCall(session1.serverRead, "bridge_state");
            assertTrue(callArgs(initialState).get("bridge_connected").getAsBoolean());
            assertEquals("World 420", callArgs(initialState).get("subtitle").getAsString());
            assertTrue(constsExp.soundMuted, "chimes must mute on session 1 connect");

            // Deliver cocoa_bottom_left stage update: awtY = 1080 - (200 + 600) = 280.
            session1.sendStageUpdate(dockedStagePayload("cocoa_bottom_left", 100, 200, 800, 600, 1080));
            JsonObject dockedState = readServiceCall(session1.serverRead, "bridge_state");
            assertTrue(callArgs(dockedState).get("docked").getAsBoolean());
            assertEquals(new Rectangle(100, 280, 800, 600), frame.bounds);
            assertTrue(frame.alwaysOnTop);

            // Notification + user interaction clear.
            runtime.onNotificationFired("Fishing spot moved");
            JsonObject alertState = readServiceCall(session1.serverRead, "bridge_state");
            assertTrue(callArgs(alertState).get("needs_attention").getAsBoolean());
            assertEquals("Fishing spot moved", callArgs(alertState).get("attention_reason").getAsString());

            runtime.onUserInteraction();
            JsonObject clearedState = readServiceCall(session1.serverRead, "bridge_state");
            assertFalse(callArgs(clearedState).get("needs_attention").getAsBoolean());
            assertTrue(callArgs(clearedState).get("attention_reason").isJsonNull());
            assertEquals("World 420", callArgs(clearedState).get("subtitle").getAsString());

            // Out-of-root screenshots (both /tmp/fake.png and a real non-symlink sibling dir)
            // MUST be rejected by real ScreenshotCaptureHandler without invoking frame requester.
            JsonObject badTmpCap = new JsonObject();
            badTmpCap.addProperty("request_id", "cap-bad-tmp");
            badTmpCap.addProperty("out_path", "/tmp/fake.png");
            session1.sendEvent(BridgeStdioTransport.TOPIC_CMD_SCREENSHOT, badTmpCap);
            JsonObject badTmpReply = readServiceCall(session1.serverRead, "bridge_screenshot_ready");
            JsonObject badTmpArgs = callArgs(badTmpReply);
            assertEquals("cap-bad-tmp", badTmpArgs.get("request_id").getAsString());
            assertFalse(badTmpArgs.get("ok").getAsBoolean());
            assertNotNull(badTmpArgs.get("error"));

            Path outsideDir = tempDir.resolve("outside");
            Files.createDirectories(outsideDir);
            JsonObject badOutCap = new JsonObject();
            badOutCap.addProperty("request_id", "cap-bad-out");
            badOutCap.addProperty("out_path", outsideDir.resolve("escape.png").toString());
            session1.sendEvent(BridgeStdioTransport.TOPIC_CMD_SCREENSHOT, badOutCap);
            JsonObject badOutReply = readServiceCall(session1.serverRead, "bridge_screenshot_ready");
            JsonObject badOutArgs = callArgs(badOutReply);
            assertEquals("cap-bad-out", badOutArgs.get("request_id").getAsString());
            assertFalse(badOutArgs.get("ok").getAsBoolean());
            assertTrue(
                badOutArgs.get("error").getAsString().contains("out_path escapes captures root"),
                "expected jail rejection error, got: " + badOutArgs
            );
            assertEquals(0, captureRequesterCalls.get(), "rejected out-of-root paths must not capture frame");

            // Valid in-root screenshot MUST write atomic 0600 PNG + matching SHA-256 on disk.
            JsonObject okCap = new JsonObject();
            okCap.addProperty("request_id", "cap-ok");
            okCap.addProperty("out_path", validOutFile.toString());
            session1.sendEvent(BridgeStdioTransport.TOPIC_CMD_SCREENSHOT, okCap);
            JsonObject okReply = readServiceCall(session1.serverRead, "bridge_screenshot_ready");
            JsonObject okArgs = callArgs(okReply);
            assertEquals("cap-ok", okArgs.get("request_id").getAsString());
            assertTrue(okArgs.get("ok").getAsBoolean(), "expected ok capture, got: " + okArgs);
            assertEquals(1, captureRequesterCalls.get());
            byte[] pngBytes = Files.readAllBytes(validOutFile);
            assertArrayEquals(
                new byte[] {(byte) 0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'},
                java.util.Arrays.copyOf(pngBytes, 8)
            );
            assertEquals(ScreenshotCaptureHandler.sha256Hex(pngBytes), okArgs.get("sha256").getAsString());
            assertEquals(
                PosixFilePermissions.fromString("rw-------"),
                Files.getPosixFilePermissions(validOutFile)
            );

            // --- Drop session 1 pipe -> verify undock + chime restore -> reconnect on session 2 ---
            session1.dropServerSide();
            assertTrue(frame.undockedLatch.await(3, TimeUnit.SECONDS), "frame must undock on pipe drop");
            assertFalse(frame.alwaysOnTop);
            assertEquals(ContainableFrame.Mode.ALWAYS, frame.containedMode);
            assertFalse(constsExp.soundMuted, "chimes must restore on disconnect");

            session2.completeHandshake();
            JsonObject reconnectedState = readServiceCall(session2.serverRead, "bridge_state");
            assertTrue(callArgs(reconnectedState).get("bridge_connected").getAsBoolean());
            assertTrue(constsExp.soundMuted, "chimes must re-mute on reconnect");
            assertEquals(OsrsBridgeRuntime.State.RUNNING_CONNECTED, runtime.getState());
            assertTrue(runtime.isRunning());
            assertTrue(runtime.isConnected());

            runtime.stop();
            assertFalse(constsExp.soundMuted, "chimes must restore on final stop");
            assertEquals(OsrsBridgeRuntime.State.STOPPED, runtime.getState());
        } finally {
            if (runtime != null) {
                runtime.stop();
            }
            session1.close();
            session2.close();
            scheduler.shutdownNow();
        }
    }

    @Test
    void stopBeforeStartShutsDownExecutorsWithoutSideEffectsAndStartAfterStopIsNoOp(@TempDir Path tempDir) {
        AtomicInteger edtSyncCalls = new AtomicInteger();
        AtomicInteger exitCalls = new AtomicInteger();
        AtomicInteger connectionOpens = new AtomicInteger();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();
        try {
            TestHost host = new TestHost();
            host.edtSync = r -> {
                edtSyncCalls.incrementAndGet();
                r.run();
            };
            host.exit = c -> exitCalls.incrementAndGet();
            host.connectionFactory = () -> {
                connectionOpens.incrementAndGet();
                throw new IOException("must not open after stop");
            };
            host.scheduler = scheduler;
            host.capturesRoot = tempDir;

            OsrsBridgeRuntime runtime = new OsrsBridgeRuntime(host);
            runtime.stop(OsrsBridgeRuntime.StopReason.FORCE_CLOSE);
            runtime.start();

            assertEquals(OsrsBridgeRuntime.State.STOPPED, runtime.getState());
            assertEquals(0, edtSyncCalls.get());
            assertEquals(0, exitCalls.get());
            assertEquals(0, connectionOpens.get());
            assertFalse(runtime.transport.isRunning());
            assertTrue(runtime.dockController.isShutdown());
            assertTrue(runtime.screenshotHandler.isShutdown());
            assertTrue(runtime.alertForwarder.isShutdown());
            assertTrue(scheduler.isShutdown());
        } finally {
            scheduler.shutdownNow();
        }
    }

    @Test
    void stopDuringStartDoesNotLeaveTransportRunning(@TempDir Path tempDir) throws Exception {
        CountDownLatch startPaused = new CountDownLatch(1);
        CountDownLatch resumeStart = new CountDownLatch(1);
        AtomicInteger connectionOpens = new AtomicInteger();
        ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();
        try (PipeSession session = new PipeSession()) {
            TestHost host = new TestHost();
            host.edtLater = task -> {
                startPaused.countDown();
                try {
                    if (!resumeStart.await(5, TimeUnit.SECONDS)) {
                        throw new AssertionError("start was not resumed");
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new AssertionError("interrupted while pausing start", e);
                }
                task.run();
            };
            host.connectionFactory = () -> {
                connectionOpens.incrementAndGet();
                return session.asClientConnection();
            };
            host.scheduler = scheduler;
            host.capturesRoot = tempDir;

            OsrsBridgeRuntime runtime = new OsrsBridgeRuntime(host);
            Thread starter = new Thread(() -> runtime.start("LOGGED_IN", 301), "owo-625-start");
            starter.start();
            assertTrue(startPaused.await(5, TimeUnit.SECONDS), "start must reach EDT resolve");

            runtime.stop(OsrsBridgeRuntime.StopReason.PLUGIN_SHUTDOWN);
            resumeStart.countDown();
            starter.join(5_000L);
            assertFalse(starter.isAlive(), "start thread must finish");

            assertEquals(OsrsBridgeRuntime.State.STOPPED, runtime.getState());
            assertFalse(runtime.isRunning());
            assertFalse(
                runtime.transport.isRunning(),
                "stop during start must not leave the transport reconnect loop running"
            );
            assertEquals(0, connectionOpens.get(), "stopped start must not open a bridge connection");
            assertTrue(runtime.dockController.isShutdown());
            assertTrue(runtime.screenshotHandler.isShutdown());
            assertTrue(runtime.alertForwarder.isShutdown());
            assertTrue(scheduler.isShutdown());
        } finally {
            scheduler.shutdownNow();
        }
    }

    @Test
    void runtimeSignaturesHaveZeroRuneLiteOrGuiceDependencies() {
        for (Class<?> cls : new Class<?>[] {OsrsBridgeRuntime.class, OsrsBridgeRuntime.Host.class}) {
            for (Field f : cls.getDeclaredFields()) {
                assertNonRuneLiteType(f.getType());
            }
            for (Method m : cls.getDeclaredMethods()) {
                assertNonRuneLiteType(m.getReturnType());
                for (Class<?> p : m.getParameterTypes()) {
                    assertNonRuneLiteType(p);
                }
            }
        }
    }

    private static void assertNonRuneLiteType(Class<?> type) {
        String name = type.getName();
        assertFalse(name.startsWith("net.runelite."), "OsrsBridgeRuntime must not depend on RuneLite: " + name);
        assertFalse(name.startsWith("javax.inject."), "OsrsBridgeRuntime must not depend on Guice/Inject: " + name);
        assertFalse(name.startsWith("com.google.inject."), "OsrsBridgeRuntime must not depend on Guice: " + name);
    }

    private static JsonObject dockedStagePayload(
        String coordSys,
        int x,
        int y,
        int width,
        int height,
        Integer primaryHeight
    ) {
        JsonObject payload = new JsonObject();
        payload.addProperty("dock_enabled", true);
        payload.addProperty("native_fullscreen", false);
        payload.addProperty("mux_frontmost", true);
        payload.addProperty("mux_visible", true);
        payload.addProperty("modal_overlay_open", false);
        payload.addProperty("selected", true);
        payload.addProperty("coordinate_system", coordSys);
        if (primaryHeight != null) {
            payload.addProperty("primary_display_height", primaryHeight);
        }
        payload.addProperty("x", x);
        payload.addProperty("y", y);
        payload.addProperty("width", width);
        payload.addProperty("height", height);
        return payload;
    }

    private static JsonObject readServiceCall(InputStream in, String expectedAction) throws IOException {
        JsonObject frame = OwoCtlFrameCodec.readFrame(in);
        assertNotNull(frame, "expected service.call '" + expectedAction + "', got EOF");
        assertEquals("service.call", frame.get("method").getAsString());
        JsonObject params = frame.getAsJsonObject("params");
        assertEquals("osrs", params.get("service_id").getAsString());
        assertEquals(expectedAction, params.get("action").getAsString());
        return frame;
    }

    private static JsonObject callArgs(JsonObject serviceCallFrame) {
        return serviceCallFrame.getAsJsonObject("params").getAsJsonObject("arguments");
    }

    private static void sendOkRes(OutputStream out, long id, JsonObject result) throws IOException {
        JsonObject res = new JsonObject();
        res.addProperty("type", "res");
        res.addProperty("id", id);
        res.addProperty("ok", true);
        res.add("result", result);
        OwoCtlFrameCodec.writeFrame(out, res);
    }

    private static void closeQuietly(AutoCloseable c) {
        try {
            c.close();
        } catch (Exception ignored) {
        }
    }
}
