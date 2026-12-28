package dev.owo.osrs;

import java.awt.Component;
import java.awt.Frame;
import java.awt.Rectangle;
import java.awt.Window;
import java.awt.event.MouseAdapter;
import java.awt.event.MouseEvent;
import java.awt.event.WindowEvent;
import java.awt.event.WindowFocusListener;
import java.lang.reflect.Field;
import javax.swing.JFrame;
import javax.swing.SwingUtilities;
import net.runelite.client.ui.ContainableFrame;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Narrow window seam for RuneLite's main {@link JFrame}/{@link ContainableFrame}.
 * Intentionally omits {@code dispose()}, {@code setUndecorated()}, and {@code setVisible(false)}
 * so runtime docking can never destroy or hide the game window.
 */
public interface FrameAdapter {
    Rectangle getBounds();

    void setBounds(Rectangle bounds);

    boolean isAlwaysOnTop();

    void setAlwaysOnTop(boolean alwaysOnTop);

    int getExtendedState();

    void setExtendedState(int state);

    void toFront();

    void toBack();

    ContainableFrame.Mode getContainedInScreen();

    void setContainedInScreen(ContainableFrame.Mode mode);

    void dispatchWindowClosing();

    /** Production Swing/AWT adapter backed by RuneLite's {@link JFrame} and canvas interaction listeners. */
    final class AwtFrameAdapter extends MouseAdapter implements FrameAdapter, WindowFocusListener {
        private static final Logger log = LoggerFactory.getLogger(AwtFrameAdapter.class);
        private final Runnable interactionCallback;
        private volatile JFrame frame;
        private volatile Component attachedCanvas;
        private ContainableFrame.Mode lastWrittenMode;

        public AwtFrameAdapter(JFrame frame) {
            this.interactionCallback = null;
            this.frame = frame;
            this.lastWrittenMode = readLiveMode(frame);
        }

        public AwtFrameAdapter(Runnable interactionCallback) {
            this.interactionCallback = interactionCallback;
            this.lastWrittenMode = ContainableFrame.Mode.RESIZING;
        }

        public static JFrame locateJFrame(Component canvas) {
            if (canvas != null) {
                Window ancestor = SwingUtilities.getWindowAncestor(canvas);
                if (ancestor instanceof JFrame) {
                    return (JFrame) ancestor;
                }
            }
            JFrame fallback = null;
            for (Window window : Window.getWindows()) {
                if (window instanceof ContainableFrame) {
                    if (window.isDisplayable()) {
                        return (JFrame) window;
                    }
                    fallback = (JFrame) window;
                } else if (fallback == null && window instanceof JFrame && window.isDisplayable()) {
                    fallback = (JFrame) window;
                }
            }
            return fallback;
        }

        public static void runOnEdtBestEffort(Runnable task) {
            if (SwingUtilities.isEventDispatchThread()) {
                task.run();
                return;
            }
            try {
                SwingUtilities.invokeAndWait(task);
            } catch (Throwable t) {
                log.debug("EDT invokeAndWait fell back to invokeLater: {}", t.toString());
                SwingUtilities.invokeLater(task);
            }
        }

        public FrameAdapter resolveOnEdt(Component canvas) {
            if (canvas != null && canvas != attachedCanvas) {
                if (attachedCanvas != null) {
                    attachedCanvas.removeMouseListener(this);
                }
                canvas.addMouseListener(this);
                attachedCanvas = canvas;
            }
            if (frame == null) {
                JFrame located = locateJFrame(canvas);
                if (located != null) {
                    frame = located;
                    lastWrittenMode = readLiveMode(located);
                    located.addWindowFocusListener(this);
                }
            }
            return frame != null ? this : null;
        }

        public void detachOnEdt() {
            Component canvas = attachedCanvas;
            attachedCanvas = null;
            if (canvas != null) {
                canvas.removeMouseListener(this);
            }
            JFrame f = frame;
            frame = null;
            if (f != null) {
                f.removeWindowFocusListener(this);
            }
        }

        @Override
        public Rectangle getBounds() {
            JFrame f = frame;
            return f != null ? f.getBounds() : null;
        }

        @Override
        public void setBounds(Rectangle bounds) {
            JFrame f = frame;
            if (f != null) {
                f.setBounds(bounds);
            }
        }

        @Override
        public boolean isAlwaysOnTop() {
            JFrame f = frame;
            return f != null && f.isAlwaysOnTop();
        }

        @Override
        public void setAlwaysOnTop(boolean alwaysOnTop) {
            JFrame f = frame;
            if (f != null) {
                f.setAlwaysOnTop(alwaysOnTop);
            }
        }

        @Override
        public int getExtendedState() {
            JFrame f = frame;
            return f != null ? f.getExtendedState() : Frame.NORMAL;
        }

        @Override
        public void setExtendedState(int state) {
            JFrame f = frame;
            if (f != null) {
                f.setExtendedState(state);
            }
        }

        @Override
        public void toFront() {
            JFrame f = frame;
            if (f != null) {
                f.toFront();
            }
        }

        @Override
        public void toBack() {
            JFrame f = frame;
            if (f != null) {
                f.toBack();
            }
        }

        @Override
        public ContainableFrame.Mode getContainedInScreen() {
            ContainableFrame.Mode live = readLiveMode(frame);
            return live != null ? live : lastWrittenMode;
        }

        @Override
        public void setContainedInScreen(ContainableFrame.Mode mode) {
            if (mode == null) {
                return;
            }
            JFrame f = frame;
            if (f instanceof ContainableFrame) {
                ((ContainableFrame) f).setContainedInScreen(mode);
            }
            lastWrittenMode = mode;
        }

        @Override
        public void dispatchWindowClosing() {
            JFrame f = frame;
            if (f != null) {
                f.dispatchEvent(new WindowEvent(f, WindowEvent.WINDOW_CLOSING));
            }
        }

        @Override
        public void mousePressed(MouseEvent e) {
            if (interactionCallback != null) {
                interactionCallback.run();
            }
        }

        @Override
        public void windowGainedFocus(WindowEvent e) {
            if (interactionCallback != null) {
                interactionCallback.run();
            }
        }

        @Override
        public void windowLostFocus(WindowEvent e) {
        }

        private static ContainableFrame.Mode readLiveMode(JFrame frame) {
            if (frame instanceof ContainableFrame) {
                try {
                    Field field = ContainableFrame.class.getDeclaredField("containedInScreen");
                    field.setAccessible(true);
                    Object value = field.get(frame);
                    if (value instanceof ContainableFrame.Mode) {
                        return (ContainableFrame.Mode) value;
                    }
                } catch (Throwable t) {
                    log.debug("Could not reflect ContainableFrame.containedInScreen: {}", t.toString());
                }
            }
            return ContainableFrame.Mode.RESIZING;
        }
    }
}
