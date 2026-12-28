package dev.owo.osrs;

import com.google.gson.JsonObject;
import java.awt.Image;
import java.nio.file.Path;
import java.time.Duration;
import java.util.Collections;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.function.Consumer;
import java.util.function.IntSupplier;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * RuneLite-free, testable runtime owning the complete OwO OSRS bridge lifecycle
 * ({@code STOPPED -> RUNNING_DISCONNECTED <-> RUNNING_CONNECTED -> STOPPING -> STOPPED})
 * behind narrow {@link Host} ports.
 */
public final class OsrsBridgeRuntime implements BridgeStdioTransport.Listener {
    public static final String DEFAULT_PLUGIN_VERSION = "2.0.0";
    public static final Duration CLIENT_SHUTDOWN_TIMEOUT = Duration.ofSeconds(2);

    private static final Logger log = LoggerFactory.getLogger(OsrsBridgeRuntime.class);

    /** Single lifecycle + connection FSM making invalid states like (STOPPED, CONNECTED) unrepresentable. */
    public enum State {
        STOPPED,
        RUNNING_DISCONNECTED,
        RUNNING_CONNECTED,
        STOPPING
    }

    public enum StopReason {
        PLUGIN_SHUTDOWN,
        JVM_SHUTDOWN_HOOK,
        FORCE_CLOSE
    }

    /** Narrow host ports for frame/EDT, frame capture, plugin reflection, transport, and exit. */
    public interface Host {
        default FrameAdapter resolveFrameAdapter() { return null; }
        default void runOnEdtLater(Runnable task) { task.run(); }
        default void runOnEdtSync(Runnable task) { task.run(); }
        default void detachInteractionListeners() {}
        default void requestNextFrame(Consumer<Image> callback) { callback.accept(null); }
        default Iterable<?> enabledPlugins() { return Collections.emptyList(); }
        default BridgeStdioTransport.ConnectionFactory connectionFactory() { return null; }
        default void dispatchClientShutdown(Duration timeout) {}
        default void exitProcess(int exitCode) {}
        default long currentTimeMillis() { return System.currentTimeMillis(); }
        default ScheduledExecutorService scheduler() { return null; }
        default Path capturesRoot() { return null; }
        default IntSupplier primaryDisplayHeightSupplier() { return null; }
        default long stageCoalesceDelayMs() { return StageDockController.COALESCE_DELAY_MS; }
        default long notificationDebounceMs() { return AlertForwarder.NOTIFICATION_DEBOUNCE_MS; }
        default long screenshotTimeoutMs() { return ScreenshotCaptureHandler.DEFAULT_TIMEOUT_MS; }
        default long pid() { return ProcessHandle.current().pid(); }
    }

    final ScheduledExecutorService scheduler;
    final ConstsExpReflectionHook constsExpHook;
    final AlertForwarder alertForwarder;
    final StageDockController dockController;
    final ScreenshotCaptureHandler screenshotHandler;
    final BridgeStdioTransport transport;

    private final Host host;
    private final long pid;

    private final Object lifecycleLock = new Object();
    private State state = State.STOPPED;
    private boolean terminated = false;

    public OsrsBridgeRuntime(Host host) {
        if (host == null) {
            throw new IllegalArgumentException("host must not be null");
        }
        this.host = host;
        this.pid = Math.max(1L, host.pid());
        ScheduledExecutorService providedScheduler = host.scheduler();
        this.scheduler = providedScheduler != null
            ? providedScheduler
            : Executors.newSingleThreadScheduledExecutor(OsrsBridgeRuntime::newSchedulerThread);

        Path capturesRoot = host.capturesRoot();
        if (capturesRoot == null) {
            capturesRoot = ScreenshotCaptureHandler.resolveDefaultCapturesRoot();
        }

        this.constsExpHook = new ConstsExpReflectionHook(host::enabledPlugins);
        this.alertForwarder = new AlertForwarder(
            this::sendBridgeState,
            constsExpHook,
            host::currentTimeMillis,
            scheduler,
            host.notificationDebounceMs(),
            pid
        );
        this.dockController = new StageDockController(
            host::resolveFrameAdapter,
            host::runOnEdtLater,
            scheduler,
            host.primaryDisplayHeightSupplier(),
            this::handleDockedChanged,
            host.stageCoalesceDelayMs()
        );
        this.screenshotHandler = new ScreenshotCaptureHandler(
            capturesRoot,
            host::requestNextFrame,
            this::sendScreenshotReply,
            scheduler,
            host.screenshotTimeoutMs()
        );
        BridgeStdioTransport.ConnectionFactory factory = host.connectionFactory();
        this.transport = factory != null
            ? new BridgeStdioTransport(this, factory, DEFAULT_PLUGIN_VERSION, pid)
            : new BridgeStdioTransport(this, DEFAULT_PLUGIN_VERSION, pid);
    }

    public void start() {
        start(null, null);
    }

    public void start(String initialGameState, Integer initialWorld) {
        synchronized (lifecycleLock) {
            if (state != State.STOPPED || terminated) {
                return;
            }
            state = State.RUNNING_DISCONNECTED;
        }
        host.runOnEdtLater(() -> {
            if (isRunning()) {
                host.resolveFrameAdapter();
            }
        });
        alertForwarder.onGameStateChanged(initialGameState, initialWorld);
        synchronized (lifecycleLock) {
            if (terminated || !isRunningState(state)) {
                return;
            }
            transport.start();
        }
        log.info("OwO OSRS Bridge runtime started (pid={})", pid);
    }

    public void stop() {
        stop(StopReason.PLUGIN_SHUTDOWN);
    }

    /** Executes the single idempotent teardown sequence once across shutdown, JVM hook, and force-close. */
    public void stop(StopReason reason) {
        StopReason effectiveReason = reason != null ? reason : StopReason.PLUGIN_SHUTDOWN;
        boolean wasRunning;
        synchronized (lifecycleLock) {
            if (terminated) {
                return;
            }
            terminated = true;
            wasRunning = isRunningState(state);
            if (wasRunning) {
                state = State.STOPPING;
            }
        }
        if (!wasRunning) {
            shutdownCollaborators();
            return;
        }
        try {
            try { constsExpHook.restoreChimes(); } catch (Throwable t) { logShutdownError(t); }
            try {
                if (effectiveReason == StopReason.JVM_SHUTDOWN_HOOK) {
                    // shortcut: off-EDT release in JVM shutdown hook avoids exit deadlock, upgrade if RuneLite adds a pre-exit EDT hook.
                    dockController.releaseAndRestoreNow();
                } else {
                    host.runOnEdtSync(this::releaseAndDetachOnEdt);
                }
            } catch (Throwable t) { logShutdownError(t); }
            try { alertForwarder.sendDisconnectedBestEffort(); } catch (Throwable t) { logShutdownError(t); }
            try { transport.stop(); } catch (Throwable t) { logShutdownError(t); }
            shutdownCollaborators();
        } finally {
            synchronized (lifecycleLock) {
                state = State.STOPPED;
            }
        }
        log.info("OwO OSRS Bridge runtime stopped (reason={})", effectiveReason);
        if (effectiveReason == StopReason.FORCE_CLOSE) {
            try { host.dispatchClientShutdown(CLIENT_SHUTDOWN_TIMEOUT); } catch (Throwable t) { logShutdownError(t); }
            try { host.exitProcess(0); } catch (Throwable t) { logShutdownError(t); }
        }
    }

    public State getState() {
        synchronized (lifecycleLock) {
            return state;
        }
    }

    public boolean isRunning() {
        synchronized (lifecycleLock) {
            return isRunningState(state);
        }
    }

    public boolean isConnected() {
        synchronized (lifecycleLock) {
            return state == State.RUNNING_CONNECTED;
        }
    }

    public void onNotificationFired(String message) {
        if (isRunning()) {
            alertForwarder.onNotificationFired(message);
        }
    }

    public void onGameStateChanged(String gameState, Integer world) {
        if (isRunning()) {
            alertForwarder.onGameStateChanged(gameState, world);
        }
    }

    public void onGameTick() {
        if (isRunning()) {
            alertForwarder.onGameTick();
        }
    }

    public void onUserInteraction() {
        if (isRunning()) {
            alertForwarder.onUserInteraction();
        }
    }

    @Override
    public void onConnected() {
        synchronized (lifecycleLock) {
            if (!isRunningState(state)) {
                return;
            }
            state = State.RUNNING_CONNECTED;
        }
        constsExpHook.muteChimesForBridge();
        synchronized (lifecycleLock) {
            if (!isRunningState(state)) {
                constsExpHook.restoreChimes();
                return;
            }
            // Publish under lifecycleLock so stop() cannot emit disconnect before this connected frame.
            alertForwarder.onConnected();
        }
    }

    @Override
    public void onDisconnected() {
        synchronized (lifecycleLock) {
            if (!isRunningState(state)) {
                return;
            }
            state = State.RUNNING_DISCONNECTED;
            constsExpHook.restoreChimes();
            alertForwarder.onDisconnected();
            dockController.onStageRemoved();
        }
    }

    @Override
    public void onCallError() {
        if (isRunning()) {
            alertForwarder.invalidateDedup();
        }
    }

    @Override
    public void onStageUpdate(StageSnapshot snapshot) {
        if (isRunning()) {
            dockController.onStageUpdate(snapshot);
        }
    }

    @Override
    public void onStageRemoved() {
        if (isRunning()) {
            dockController.onStageRemoved();
        }
    }

    @Override
    public void onScreenshotCommand(String requestId, String outPath) {
        if (isRunning()) {
            screenshotHandler.handleScreenshotCommand(requestId, outPath);
        }
    }

    @Override
    public void onCloseCommand(boolean force) {
        if (!isRunning()) {
            return;
        }
        if (force) {
            // Skip WINDOW_CLOSING on force=true so RuneLite's modal exit confirm dialog cannot hang the EDT.
            stop(StopReason.FORCE_CLOSE);
            return;
        }
        // Graceful close: keep chimes muted while still connected in case the user cancels RuneLite's exit dialog.
        host.runOnEdtLater(this::performGracefulCloseOnEdt);
    }

    private static boolean isRunningState(State s) {
        return s == State.RUNNING_DISCONNECTED || s == State.RUNNING_CONNECTED;
    }

    private void releaseAndDetachOnEdt() {
        dockController.releaseAndRestoreNow();
        host.detachInteractionListeners();
    }

    private void performGracefulCloseOnEdt() {
        if (!isRunning()) {
            return;
        }
        dockController.releaseAndRestoreNow();
        FrameAdapter adapter = host.resolveFrameAdapter();
        if (adapter != null) {
            adapter.dispatchWindowClosing();
        }
    }

    private void handleDockedChanged(boolean docked) {
        if (isRunning()) {
            alertForwarder.onDockedChanged(docked);
        }
    }

    private boolean sendBridgeState(JsonObject args) {
        return transport.sendServiceCall("osrs", "bridge_state", args);
    }

    private void sendScreenshotReply(JsonObject args) {
        transport.sendServiceCall("osrs", "bridge_screenshot_ready", args);
    }

    private void shutdownCollaborators() {
        try { dockController.shutdown(); } catch (Throwable t) { logShutdownError(t); }
        try { screenshotHandler.shutdown(); } catch (Throwable t) { logShutdownError(t); }
        try { alertForwarder.shutdown(); } catch (Throwable t) { logShutdownError(t); }
        try { scheduler.shutdownNow(); } catch (Throwable t) { logShutdownError(t); }
    }

    private static void logShutdownError(Throwable t) {
        log.debug("Shutdown error: {}", t.toString());
    }

    private static Thread newSchedulerThread(Runnable r) {
        Thread t = new Thread(r, "owo-osrs-bridge-scheduler");
        t.setDaemon(true);
        return t;
    }
}
