package dev.propel.renew;

import java.io.File;
import java.lang.instrument.Instrumentation;
import java.lang.reflect.InvocationTargetException;
import java.util.jar.JarFile;

/**
 * propel-renew-agent: gives every server restored from one snapshot random numbers of its own.
 *
 * <p>Propel reseeds the guest's kernel after a restore, but a generator in the JVM's heap never asks
 * the kernel again: it goes on from the snapshot's state, the same in every clone. Two clones then
 * shuffle the same loot, and an entity gets the UUID that another one already has.
 *
 * <p>Guest init asks for the renewal through a Unix socket (the agent's argument) after each restore's
 * clock step, before any client is let in, and waits for the answer ({@link Listener}).
 *
 * <p>As Propel's hand in the JVM it does one thing more, for the build: {@link SpawnChunks}.
 *
 * <p>A server without this agent works, so nothing here may stop one from starting.
 */
public final class RenewAgent {
    private RenewAgent() {}

    public static void premain(String socket, Instrumentation inst) {
        try {
            // The rewritten java.base classes can only call what the bootstrap loader has. This class
            // is the only one of the jar that the system loader defines: it asks its parents first.
            File jar = new File(RenewAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI());
            inst.appendToBootstrapClassLoaderSearch(new JarFile(jar));
            Class<?> renewer = Class.forName("dev.propel.renew.Renewer", true, null);
            renewer.getMethod("install", Instrumentation.class, String.class).invoke(null, inst, socket);
        } catch (Throwable e) {
            Throwable cause = e instanceof InvocationTargetException ? e.getCause() : e;
            System.out.println("[propel-renew] not installed, clones will share random numbers: " + cause);
        }
    }
}
