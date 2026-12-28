package dev.owo.osrs;

import java.awt.Image;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Consumer;
import javax.inject.Inject;
import javax.swing.SwingUtilities;
import net.runelite.api.Client;
import net.runelite.api.GameState;
import net.runelite.api.events.GameStateChanged;
import net.runelite.api.events.GameTick;
import net.runelite.client.eventbus.EventBus;
import net.runelite.client.eventbus.Subscribe;
import net.runelite.client.events.ClientShutdown;
import net.runelite.client.events.NotificationFired;
import net.runelite.client.plugins.Plugin;
import net.runelite.client.plugins.PluginDescriptor;
import net.runelite.client.plugins.PluginManager;
import net.runelite.client.ui.DrawManager;

/** Thin RuneLite/Guice shell wiring host callbacks into {@link OsrsBridgeRuntime}. */
@PluginDescriptor(
    name = "OwO OSRS Bridge",
    description = "Zero-TCC stage docking, DrawManager capture, and alert forwarding for The OwO Line v2",
    tags = {"owo", "mux", "dock", "bridge", "capture"}
)
public final class OwoOsrsBridgePlugin extends Plugin implements OsrsBridgeRuntime.Host {
    @Inject private Client client;
    @Inject private DrawManager drawManager;
    @Inject private EventBus eventBus;
    @Inject private PluginManager pluginManager;
    private FrameAdapter.AwtFrameAdapter frameAdapter;
    private volatile OsrsBridgeRuntime runtime;
    private Thread shutdownHook;

    @Override protected void startUp() {
        OsrsBridgeRuntime rt = new OsrsBridgeRuntime(this);
        frameAdapter = new FrameAdapter.AwtFrameAdapter(rt::onUserInteraction);
        runtime = rt;
        shutdownHook = new Thread(() -> rt.stop(OsrsBridgeRuntime.StopReason.JVM_SHUTDOWN_HOOK), "owo-osrs-bridge-shutdown");
        Runtime.getRuntime().addShutdownHook(shutdownHook);
        GameState gs = client != null ? client.getGameState() : null;
        rt.start(gs != null ? gs.name() : null, client != null && client.getWorld() > 0 ? client.getWorld() : null);
    }

    @Override protected void shutDown() {
        Thread hook = shutdownHook;
        shutdownHook = null;
        if (hook != null) { try { Runtime.getRuntime().removeShutdownHook(hook); } catch (IllegalStateException ignored) { /* JVM is already shutting down. */ } }
        OsrsBridgeRuntime rt = runtime;
        runtime = null;
        if (rt != null) rt.stop(OsrsBridgeRuntime.StopReason.PLUGIN_SHUTDOWN);
    }

    @Subscribe public void onNotificationFired(NotificationFired e) { OsrsBridgeRuntime rt = runtime; if (rt != null && e != null) rt.onNotificationFired(e.getMessage()); }
    @Subscribe public void onGameStateChanged(GameStateChanged e) { OsrsBridgeRuntime rt = runtime; if (rt != null && e != null) rt.onGameStateChanged(e.getGameState() != null ? e.getGameState().name() : null, client != null && client.getWorld() > 0 ? client.getWorld() : null); }
    @Subscribe public void onGameTick(GameTick e) { OsrsBridgeRuntime rt = runtime; if (rt != null) rt.onGameTick(); }

    @Override public FrameAdapter resolveFrameAdapter() { return frameAdapter != null ? frameAdapter.resolveOnEdt(client != null ? client.getCanvas() : null) : null; }
    @Override public void runOnEdtLater(Runnable task) { SwingUtilities.invokeLater(task); }
    @Override public void runOnEdtSync(Runnable task) { FrameAdapter.AwtFrameAdapter.runOnEdtBestEffort(task); }
    @Override public void detachInteractionListeners() { if (frameAdapter != null) frameAdapter.detachOnEdt(); }
    @Override public void requestNextFrame(Consumer<Image> cb) { drawManager.requestNextFrameListener(cb); }
    @Override public void exitProcess(int code) { System.exit(code); }
    @Override public void dispatchClientShutdown(Duration timeout) {
        if (eventBus == null) return;
        ClientShutdown ev = new ClientShutdown();
        eventBus.post(ev);
        ev.waitForAllConsumers(timeout);
    }
    @Override public Iterable<?> enabledPlugins() {
        List<Plugin> out = new ArrayList<>();
        if (pluginManager != null) for (Plugin p : pluginManager.getPlugins()) if (pluginManager.isPluginEnabled(p)) out.add(p);
        return out;
    }
}
