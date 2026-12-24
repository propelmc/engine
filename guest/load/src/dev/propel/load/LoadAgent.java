package dev.propel.load;

import java.lang.instrument.Instrumentation;

/**
 * propel-load-agent: loads plugins into a server that runs already.
 *
 * <p>A build then doesn't have to start the server again because a plugin has changed: it restores the
 * server without plugins, and guest init asks for these through a Unix socket (the agent's argument,
 * {@link Listener}).
 *
 * <p>Until then the agent is one thread that waits in {@code accept}, and no class is changed. A server
 * without it works, so nothing here may stop one from starting.
 */
public final class LoadAgent {
    private LoadAgent() {}

    public static void premain(String socket, Instrumentation inst) {
        try {
            Listener.start(socket, inst);
        } catch (Throwable e) {
            System.out.println("[propel-load] not installed, this server takes no plugins once it runs: " + e);
        }
    }
}
