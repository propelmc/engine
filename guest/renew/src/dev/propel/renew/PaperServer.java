package dev.propel.renew;

import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.lang.reflect.Method;
import java.security.ProtectionDomain;
import java.util.Optional;

/**
 * The server in this JVM, if it is Paper or Purpur: their way to it is a static method. On Fabric nothing
 * leads there. Folia is left out, as it has no thread that could be asked to do something between two ticks.
 *
 * <p>For the listener's thread only.
 */
final class PaperServer implements ClassFileTransformer {
    private static final String SERVER = "net.minecraft.server.MinecraftServer";
    private static final String REGIONIZED = "io.papermc.paper.threadedregions.RegionizedServer";

    private final Instrumentation inst;
    private volatile ClassLoader loader;
    /**
     * Null until somebody has looked. That is before the snapshot, as looking for a class that isn't
     * there goes through every library of the server.
     */
    private Optional<Method> getServer;

    PaperServer(Instrumentation inst) {
        this.inst = inst;
        inst.addTransformer(this);
    }

    /** Waits for the server's class, only to learn who loads it. */
    @Override
    public byte[] transform(
            Module module, ClassLoader loader, String name, Class<?> type, ProtectionDomain domain, byte[] bytes) {
        if (SERVER.replace('.', '/').equals(name)) {
            this.loader = loader;
            inst.removeTransformer(this);
        }
        return null;
    }

    /** Null if there is none, or it hasn't got that far. */
    Object get() throws ReflectiveOperationException {
        if (loader == null) return null;
        if (getServer == null) getServer = find();
        return getServer.isPresent() ? getServer.get().invoke(null) : null;
    }

    /** A class of the server's, which is not initialized by this. */
    Class<?> type(String name) throws ClassNotFoundException {
        return Class.forName(name, false, loader);
    }

    private Optional<Method> find() throws ClassNotFoundException {
        try {
            type(REGIONIZED);
            return Optional.empty();
        } catch (ClassNotFoundException notFolia) {
            // Go on.
        }
        try {
            return Optional.of(type(SERVER).getMethod("getServer"));
        } catch (NoSuchMethodException e) {
            return Optional.empty();
        }
    }
}
